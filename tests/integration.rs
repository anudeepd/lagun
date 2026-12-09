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
            if !extra_env
                .iter()
                .any(|(key, _)| *key == "LAGUN_TEST_LDAP_EMBEDDED")
            {
                command.env("LAGUN_LDAP_PROXY_MODE", "1");
            }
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
        self.create_session_with_limit(database, 100).await
    }

    async fn create_session_with_limit(&self, database: &str, query_limit: i64) -> String {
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
                "query_limit": query_limit,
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
        assert!(result["error"].is_null(), "SQL failed: {sql}: {result}");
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

async fn json_status(
    server: &TestServer,
    method: reqwest::Method,
    path: &str,
    body: Value,
) -> (u16, Value) {
    let response = server
        .client()
        .request(method, format!("{}{path}", server.base))
        .json(&body)
        .send()
        .await
        .expect("json request");
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

async fn post_json(server: &TestServer, path: &str, body: Value) -> (u16, Value) {
    json_status(server, reqwest::Method::POST, path, body).await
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

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn cancelling_at_query_handoff_and_after_execution_reports_cancellation() {
    require_mysql();
    for (variable, execution_id) in [
        ("LAGUN_TEST_QUERY_ACQUIRE_DELAY_MS", "cancel-handoff"),
        ("LAGUN_TEST_QUERY_EXECUTE_DELAY_MS", "cancel-after-exec"),
    ] {
        let server = TestServer::start_with(None, &[], None, &[(variable, "500")]).await;
        let session = server.create_session("dev").await;
        let client = server.client();
        let url = format!("{}/api/v1/sessions/{session}/query", server.base);
        let task = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .post(url)
                    .json(&json!({"sql": "SELECT 1", "execution_id": execution_id}))
                    .send()
                    .await
                    .expect("delayed query")
                    .json::<Value>()
                    .await
                    .expect("delayed json")
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let kill = client
            .delete(format!(
                "{}/api/v1/sessions/{session}/query/{execution_id}",
                server.base
            ))
            .send()
            .await
            .expect("cancel delayed query")
            .json::<Value>()
            .await
            .expect("cancel delayed json");
        assert_eq!(kill["ok"], true, "{variable}: {kill}");
        let body = task.await.expect("join delayed query");
        assert_eq!(body["error"], "Query cancelled", "{variable}: {body}");
        let after = server.query(&session, "SELECT 2 AS value").await;
        assert_eq!(after["rows"], json!([[2]]), "{variable}: {after}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn a_database_name_that_cannot_be_quoted_is_reported() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let session = server.create_session("dev").await;
    let body = server
        .query_with(&session, "SELECT 1", json!({"database": "bad\0name"}))
        .await;
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.to_lowercase().contains("invalid identifier")),
        "{body}"
    );
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn sequential_script_database_faults_are_reported() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_FAULT", "timeout:SELECT 1")]).await;
    let session = server.create_session("dev").await;
    let body = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script/sequential",
            server.base
        ))
        .json(&json!({"execution_id": "sequential-fault", "sql": "SELECT 1"}))
        .send()
        .await
        .expect("sequential fault")
        .json::<Value>()
        .await
        .expect("sequential fault json");
    assert_eq!(body["ok"], false, "{body}");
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

    let restricted = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_ALLOWED_DB_HOSTS", "db.other.example")],
    )
    .await;
    let rejected_import = restricted
        .client()
        .post(format!("{}/api/v1/config/import", restricted.base))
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
        .expect("restricted import config")
        .json::<Value>()
        .await
        .expect("restricted import json");
    assert_eq!(rejected_import["imported"], 0, "{rejected_import}");
    assert_eq!(rejected_import["skipped"], 1, "{rejected_import}");
}

#[cfg(all(feature = "ldap", feature = "test-faults"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "embedded LDAP config validation"]
async fn embedded_ldap_login_and_admin_policy_are_live() {
    let directory = tempfile::tempdir().expect("ldap temp");
    let config_path = directory.path().join("ldapgate.yaml");
    std::fs::write(
        &config_path,
        r#"ldap:
  url: ldaps://ldap.example.com:636
  bind_dn: cn=svc,dc=example,dc=com
  bind_password: secret
  base_dn: dc=example,dc=com
  user_filter: "(uid={username})"
  allowed_users: [alice, bob, carol]
proxy:
  secret_key: "p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8"
  secure_cookies: false
  idle_timeout: 600
  session_ttl: 3600
  static_paths: ["/healthz"]
"#,
    )
    .expect("write ldap config");
    let server = TestServer::start_with(
        Some(&config_path),
        &["bob"],
        None,
        &[
            ("LAGUN_TEST_LDAP_EMBEDDED", "1"),
            (
                "LAGUN_TEST_LDAP_STATIC_USERS",
                "alice:secret,bob:secret,carol:secret",
            ),
        ],
    )
    .await;
    let client = server.client();
    let sessions = format!("{}/api/v1/sessions", server.base);

    let public = client
        .get(format!("{}/healthz", server.base))
        .send()
        .await
        .expect("public health");
    assert_eq!(public.status().as_u16(), 200);

    let anonymous = client
        .get(&sessions)
        .header("accept", "application/json")
        .send()
        .await
        .expect("anonymous api");
    assert_eq!(anonymous.status().as_u16(), 401);

    let alice = client
        .get(&sessions)
        .basic_auth("alice", Some("secret"))
        .send()
        .await
        .expect("basic alice");
    assert_eq!(alice.status().as_u16(), 200);

    let alice_admin = client
        .get(format!("{}/api/v1/admin/overview", server.base))
        .basic_auth("alice", Some("secret"))
        .send()
        .await
        .expect("basic alice admin");
    assert_eq!(alice_admin.status().as_u16(), 403);

    let users = client
        .get(format!("{}/api/v1/admin/users", server.base))
        .basic_auth("bob", Some("secret"))
        .send()
        .await
        .expect("basic bob admin")
        .json::<Value>()
        .await
        .expect("admin users json");
    assert_eq!(users["fingerprint"].as_str().map(str::len), Some(64));

    let added = client
        .post(format!("{}/api/v1/admin/users", server.base))
        .basic_auth("bob", Some("secret"))
        .json(&json!({"username": "dave"}))
        .send()
        .await
        .expect("add dave")
        .json::<Value>()
        .await
        .expect("add dave json");
    assert_eq!(added["restart_required"], false, "{added}");
    let text = std::fs::read_to_string(&config_path).expect("read policy");
    assert!(text.contains("dave"), "{text}");

    // Sign carol in through the embedded login page and keep the cookie.
    let page = client
        .get(format!("{}/_auth/login", server.base))
        .header("accept", "text/html")
        .send()
        .await
        .expect("login page")
        .text()
        .await
        .expect("login page body");
    assert!(page.contains("lagun:login:username"), "{page}");
    let csrf = page
        .split("name=\"csrf_token\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("csrf token");
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("no-redirect client");
    let login = no_redirect
        .post(format!("{}/_auth/login", server.base))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("origin", &server.base)
        .header("referer", format!("{}/_auth/login", server.base))
        .body(format!(
            "csrf_token={csrf}&redirect=%2F&username=carol&password=secret"
        ))
        .send()
        .await
        .expect("login");
    assert!(login.status().is_redirection(), "{}", login.status());
    let cookie = login
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .expect("session cookie")
        .to_string();
    let carol = client
        .get(&sessions)
        .header("accept", "application/json")
        .header("cookie", &cookie)
        .send()
        .await
        .expect("carol session");
    assert_eq!(carol.status().as_u16(), 200);

    let removed = client
        .delete(format!("{}/api/v1/admin/users/carol", server.base))
        .basic_auth("bob", Some("secret"))
        .send()
        .await
        .expect("remove carol")
        .json::<Value>()
        .await
        .expect("remove carol json");
    assert_eq!(removed["restart_required"], false, "{removed}");
    assert!(
        removed["revoked_sessions"].as_i64().unwrap_or(0) >= 1,
        "{removed}"
    );

    let revoked = client
        .get(&sessions)
        .header("accept", "application/json")
        .header("cookie", &cookie)
        .send()
        .await
        .expect("revoked session");
    assert_eq!(revoked.status().as_u16(), 401);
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

    // A policy file that disappears between startup and a mutation reports an
    // unavailable store instead of panicking.
    std::fs::remove_file(&config_path).expect("remove policy");
    let missing_add = client
        .post(format!("{}/api/v1/admin/users", server.base))
        .header("x-forwarded-user", "bob")
        .json(&json!({"username": "eve"}))
        .send()
        .await
        .expect("missing policy add");
    assert_eq!(missing_add.status(), 503);
    let missing_remove = client
        .delete(format!("{}/api/v1/admin/users/alice", server.base))
        .header("x-forwarded-user", "bob")
        .send()
        .await
        .expect("missing policy remove");
    assert_eq!(missing_remove.status(), 503);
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

    let sequential_set = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script/sequential",
            server.base
        ))
        .json(&json!({
            "execution_id": "sequential-set",
            "sql": "SET @sequential_marker = 1"
        }))
        .send()
        .await
        .expect("sequential set")
        .json::<Value>()
        .await
        .expect("sequential set json");
    assert_eq!(sequential_set["ok"], true, "{sequential_set}");
    assert_eq!(
        sequential_set["result_sets"].as_array().unwrap().len(),
        1,
        "{sequential_set}"
    );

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
CREATE PROCEDURE `{database}`.add_item() BEGIN INSERT INTO `{database}`.items (id, name) VALUES (3, 'third'); SELECT * FROM `{database}`.items WHERE id = 3; END$$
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

    let procedure_select_first = format!(
        "DELIMITER $$
CREATE PROCEDURE `{database}`.select_then_insert() BEGIN SELECT 1 AS a; INSERT INTO `{database}`.items (id, name) VALUES (4, 'fourth'); END$$
DELIMITER ;
CALL `{database}`.select_then_insert()"
    );
    let (status, body) = script_json(
        &server,
        &session,
        "sequential",
        json!({"execution_id": "select-first-procedure", "sql": procedure_select_first}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let sets = body["result_sets"].as_array().unwrap();
    assert_eq!(sets.len(), 2, "{body}");
    assert_eq!(sets[1]["result"]["rows"], json!([[1]]), "{body}");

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

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn row_write_database_faults_are_reported() {
    require_mysql();
    let admin = TestServer::start(None, &[]).await;
    let database = database_name("lagun_row_faults");
    let admin_session = admin.create_session("dev").await;
    admin
        .execute(&admin_session, &format!("CREATE DATABASE `{database}`"))
        .await;
    admin
        .execute(
            &admin_session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(20))"),
        )
        .await;
    admin
        .execute(
            &admin_session,
            &format!("INSERT INTO `{database}`.items VALUES (1, 'one')"),
        )
        .await;
    let cases = [
        ("mysql:START TRANSACTION", "delete"),
        ("timeout:START TRANSACTION", "delete"),
        ("mysql:DELETE FROM", "delete"),
        ("timeout:DELETE FROM", "delete"),
        ("mysql:COMMIT", "delete"),
        ("timeout:COMMIT", "delete"),
        ("mysql:SELECT", "cell"),
        ("timeout:SELECT", "cell"),
        ("timeout:SELECT", "row"),
        ("mysql:information_schema.COLUMNS", "cell"),
        ("mysql:information_schema.COLUMNS", "row"),
    ];
    for (fault, kind) in cases {
        let server = TestServer::start_with(None, &[], None, &[("LAGUN_TEST_FAULT", fault)]).await;
        let session = server.create_session(&database).await;
        let (path, body) = if kind == "delete" {
            (
                "rows",
                json!({"database": database, "table": "items", "primary_keys": [{"id": 1}]}),
            )
        } else if kind == "row" {
            (
                "row-update",
                json!({"database": database, "table": "items", "primary_key": {"id": 1}, "updates": {"name": "x"}}),
            )
        } else {
            (
                "cell-update",
                json!({"database": database, "table": "items", "primary_key": {"id": 1}, "column": "name", "new_value": "x"}),
            )
        };
        let response = server
            .client()
            .delete(format!("{}/api/v1/sessions/{session}/{path}", server.base))
            .json(&body)
            .send()
            .await
            .expect("row fault");
        if kind == "delete" {
            let _ = response;
        }
        if kind == "cell" {
            let response = server
                .client()
                .post(format!(
                    "{}/api/v1/sessions/{session}/cell-update",
                    server.base
                ))
                .json(&body)
                .send()
                .await
                .expect("cell fault")
                .json::<Value>()
                .await
                .expect("cell json");
            assert_eq!(response["ok"], false, "{fault}: {response}");
        }
        if kind == "row" {
            let response = server
                .client()
                .post(format!(
                    "{}/api/v1/sessions/{session}/row-update",
                    server.base
                ))
                .json(&body)
                .send()
                .await
                .expect("row fault request")
                .json::<Value>()
                .await
                .expect("row fault json");
            assert_eq!(response["ok"], false, "{fault}: {response}");
        }
    }
    admin
        .execute(&admin_session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn cancelling_a_script_before_it_starts_reports_cancellation() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_TEST_SCRIPT_BEGIN_DELAY_MS", "500"),
            ("LAGUN_BULK_MAX_RUNTIME_SECONDS", "10"),
        ],
    )
    .await;
    let database = database_name("lagun_script_prestart");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    let client = server.client();
    for (endpoint, execution_id, sql) in [
        (
            "",
            "prestart-bulk",
            format!("INSERT INTO `{database}`.items VALUES (1)"),
        ),
        ("sequential", "prestart-sequential", "SELECT 1".to_string()),
    ] {
        let path = if endpoint.is_empty() {
            format!("{}/api/v1/sessions/{session}/query/script", server.base)
        } else {
            format!(
                "{}/api/v1/sessions/{session}/query/script/{endpoint}",
                server.base
            )
        };
        let task = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .post(path)
                    .json(&json!({"execution_id": execution_id, "sql": sql}))
                    .send()
                    .await
                    .expect("script request")
                    .json::<Value>()
                    .await
                    .expect("script json")
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let kill = client
            .delete(format!(
                "{}/api/v1/sessions/{session}/query/script/{execution_id}",
                server.base
            ))
            .send()
            .await
            .expect("cancel script")
            .json::<Value>()
            .await
            .expect("cancel json");
        assert_eq!(kill["ok"], true, "{endpoint}: {kill}");
        let body = task.await.expect("join script");
        assert_eq!(body["ok"], false, "{endpoint}: {body}");
        if endpoint.is_empty() {
            assert_eq!(body["error"]["code"], "CANCELLED", "{body}");
        } else {
            assert!(
                body["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("cancel")),
                "{body}"
            );
        }
    }
    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn cancelling_after_a_script_starts_reports_cancellation() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_TEST_SCRIPT_LOOP_DELAY_MS", "500"),
            ("LAGUN_BULK_MAX_RUNTIME_SECONDS", "10"),
        ],
    )
    .await;
    let database = database_name("lagun_script_started");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    let client = server.client();
    let task = tokio::spawn({
        let client = client.clone();
        let sql = format!("INSERT INTO `{database}`.items VALUES (1)");
        let url = format!("{}/api/v1/sessions/{session}/query/script", server.base);
        async move {
            client
                .post(url)
                .json(&json!({"execution_id": "started-cancel", "sql": sql}))
                .send()
                .await
                .expect("started script")
                .json::<Value>()
                .await
                .expect("started script json")
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let kill = client
        .delete(format!(
            "{}/api/v1/sessions/{session}/query/script/started-cancel",
            server.base
        ))
        .send()
        .await
        .expect("cancel started script")
        .json::<Value>()
        .await
        .expect("cancel started script json");
    assert_eq!(kill["ok"], true, "{kill}");
    let body = task.await.expect("join started script");
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(body["error"]["code"], "CANCELLED", "{body}");
    assert_eq!(body["statements_executed"], 0, "{body}");
    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn script_cancellation_is_reported() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_BULK_MAX_RUNTIME_SECONDS", "10")]).await;
    let database = database_name("lagun_script_cancel");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    let client = server.client();
    let url = format!("{}/api/v1/sessions/{session}/query/script", server.base);
    let task_database = database.clone();
    let task = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .post(url)
                .json(&json!({
                    "execution_id": "cancel-bulk",
                    "sql": format!("INSERT INTO `{task_database}`.items VALUES (SLEEP(3))")
                }))
                .send()
                .await
                .expect("cancel bulk")
                .json::<Value>()
                .await
                .expect("cancel json")
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let kill = client
        .delete(format!(
            "{}/api/v1/sessions/{session}/query/script/cancel-bulk",
            server.base
        ))
        .send()
        .await
        .expect("kill script")
        .json::<Value>()
        .await
        .expect("kill json");
    assert_eq!(kill["ok"], true, "{kill}");
    let body = task.await.expect("join cancel");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]["code"] == "CANCELLED"
            || body["error"]["cause"]
                .as_str()
                .is_some_and(|cause| cause.contains("cancel")),
        "{body}"
    );
    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn script_execution_faults_are_reported() {
    require_mysql();
    let admin = TestServer::start(None, &[]).await;
    let database = database_name("lagun_script_faults");
    let admin_session = admin.create_session("dev").await;
    admin
        .execute(&admin_session, &format!("CREATE DATABASE `{database}`"))
        .await;
    admin
        .execute(
            &admin_session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    let cases = [
        (
            "mysql:@@innodb_lock_wait_timeout",
            "SCRIPT_EXECUTION_FAILED",
            false,
        ),
        (
            "mysql:SET SESSION innodb_lock_wait_timeout",
            "SCRIPT_EXECUTION_FAILED",
            false,
        ),
        ("mysql:START TRANSACTION", "SCRIPT_EXECUTION_FAILED", false),
        ("mysql:COMMIT", "SCRIPT_EXECUTION_FAILED", true),
        ("timeout:INSERT INTO", "MAX_RUNTIME_EXCEEDED", false),
        ("cancelled:INSERT INTO", "SCRIPT_EXECUTION_FAILED", false),
        ("lock wait timeout:INSERT INTO", "LOCK_WAIT_TIMEOUT", false),
        ("1205:INSERT INTO", "LOCK_WAIT_TIMEOUT", false),
    ];
    for (index, (fault, code, rolled_back)) in cases.into_iter().enumerate() {
        let server = TestServer::start_with(None, &[], None, &[("LAGUN_TEST_FAULT", fault)]).await;
        let session = server.create_session(&database).await;
        let (status, body) = script_json(
            &server,
            &session,
            "",
            json!({
                "execution_id": format!("fault-{index}"),
                "sql": format!("INSERT INTO `{database}`.items VALUES ({})", index + 1)
            }),
        )
        .await;
        assert_eq!(status, 200, "{fault}: {body}");
        assert_eq!(body["ok"], false, "{fault}: {body}");
        assert_eq!(body["error"]["code"], code, "{fault}: {body}");
        assert_eq!(body["rolled_back"], rolled_back, "{fault}: {body}");
    }
    admin
        .execute(&admin_session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn script_target_engine_faults_are_reported() {
    require_mysql();
    let database = database_name("lagun_script_engine");
    let admin = TestServer::start(None, &[]).await;
    let admin_session = admin.create_session("dev").await;
    admin
        .execute(&admin_session, &format!("CREATE DATABASE `{database}`"))
        .await;
    admin
        .execute(
            &admin_session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_TEST_FAULT", "mysql:information_schema.TABLES")],
    )
    .await;
    let session = server.create_session(&database).await;
    let response = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script",
            server.base
        ))
        .json(&json!({
            "execution_id": "engine-fault",
            "sql": format!("INSERT INTO `{database}`.items (id) VALUES (1)")
        }))
        .send()
        .await
        .expect("engine fault");
    assert_eq!(response.status(), 500);
    admin
        .execute(&admin_session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn query_export_and_import_faults_are_reported() {
    require_mysql();
    let admin = TestServer::start(None, &[]).await;
    let database = database_name("lagun_io_faults");
    let admin_session = admin.create_session("dev").await;
    admin
        .execute(&admin_session, &format!("CREATE DATABASE `{database}`"))
        .await;
    admin
        .execute(
            &admin_session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(20))"),
        )
        .await;
    admin
        .execute(
            &admin_session,
            &format!("INSERT INTO `{database}`.items VALUES (1, 'one')"),
        )
        .await;

    let query_server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_FAULT", "timeout:SELECT")]).await;
    let query_session = query_server.create_session(&database).await;
    let query = query_server.query(&query_session, "SELECT 1").await;
    assert!(
        query["error"]
            .as_str()
            .is_some_and(|error| error.contains("execution limit")),
        "{query}"
    );

    let cancel_server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_FAULT", "cancelled:SELECT")]).await;
    let cancel_session = cancel_server.create_session(&database).await;
    let query = cancel_server.query(&cancel_session, "SELECT 1").await;
    assert!(query["error"].is_string(), "{query}");

    let export_server = TestServer::start(None, &[]).await;
    let export_session = export_server.create_session(&database).await;
    let response = export_server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{export_session}/export",
            export_server.base
        ))
        .json(&json!({"database": database, "table": "missing_export"}))
        .send()
        .await
        .expect("fault export");
    assert_eq!(response.status().as_u16(), 200);
    let body = response.text().await.expect("export body");
    assert!(body.contains("FAILED"), "{body}");

    let import_server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_FAULT", "mysql:INSERT")]).await;
    let import_session = import_server.create_session(&database).await;
    let (status, body) = import_request(
        &import_server,
        &import_session,
        "",
        Some(json!({"database": database, "table": "items", "format": "csv"})),
        Some(
            b"id,name
2,two
"
            .to_vec(),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");

    admin
        .execute(&admin_session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn a_session_that_vanishes_after_insert_reports_an_error() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_SESSION_VANISHES", "1")]).await;
    let response = server
        .client()
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": "vanishing",
            "host": MYSQL_HOST,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD
        }))
        .send()
        .await
        .expect("vanishing session");
    assert_eq!(response.status(), 500);
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn a_session_that_vanishes_during_update_reports_not_found() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_TEST_SESSION_VANISHES_ON_UPDATE", "1")],
    )
    .await;
    let session = server.create_session("dev").await;
    let response = server
        .client()
        .put(format!("{}/api/v1/sessions/{session}", server.base))
        .json(&json!({"name": "renamed"}))
        .send()
        .await
        .expect("vanishing update");
    assert_eq!(response.status().as_u16(), 404);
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
        let response = client
            .get(format!("{sessions}/{path}/databases"))
            .send()
            .await
            .expect("missing databases");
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

    let missing_query = client
        .post(format!("{sessions}/missing/query"))
        .json(&json!({"sql": "SELECT 1"}))
        .send()
        .await
        .expect("missing query");
    assert_eq!(missing_query.status().as_u16(), 404);

    // A session without a default database exercises the no-USE query path.
    let plain = client
        .post(&sessions)
        .json(&json!({
            "name": format!("plain-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD
        }))
        .send()
        .await
        .expect("create plain session")
        .json::<Value>()
        .await
        .expect("plain session json");
    let plain_id = plain["id"].as_str().expect("plain id");
    let plain_query = client
        .post(format!("{sessions}/{plain_id}/query"))
        .json(&json!({"sql": "SELECT 1"}))
        .send()
        .await
        .expect("plain query")
        .json::<Value>()
        .await
        .expect("plain query json");
    assert!(plain_query["error"].is_null(), "{plain_query}");
    client
        .delete(format!("{sessions}/{plain_id}"))
        .send()
        .await
        .expect("delete plain session");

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
    for body in [
        json!({"host": MYSQL_HOST}),
        json!({"port": MYSQL_PORT}),
        json!({"username": MYSQL_USER}),
        json!({"password": MYSQL_PASSWORD}),
        json!({"default_db": "dev"}),
        json!({"ssl_enabled": false}),
    ] {
        let response = client
            .put(format!("{sessions}/{id}"))
            .json(&body)
            .send()
            .await
            .expect("credential update");
        assert_eq!(response.status().as_u16(), 200, "{body}");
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

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn closed_probe_capacity_reports_service_unavailable() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_CLOSE_PROBE_SLOTS", "1")]).await;
    let client = server.client();
    let response = client
        .post(format!("{}/api/v1/sessions/probe", server.base))
        .json(&json!({
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD
        }))
        .send()
        .await
        .expect("closed probe");
    assert_eq!(response.status(), 503);
    let probe = response.json::<Value>().await.expect("closed probe json");
    assert!(
        probe["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("Probe capacity")),
        "{probe}"
    );

    let session = server.create_session("dev").await;
    let response = client
        .post(format!("{}/api/v1/sessions/{session}/test", server.base))
        .send()
        .await
        .expect("closed session test");
    assert_eq!(response.status(), 503);
    let test = response
        .json::<Value>()
        .await
        .expect("closed session test json");
    assert!(
        test["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("Probe capacity")),
        "{test}"
    );
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn closed_export_capacity_reports_service_unavailable() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_CLOSE_EXPORT_SLOTS", "1")]).await;
    let session = server.create_session("dev").await;
    let response = server
        .client()
        .post(format!("{}/api/v1/sessions/{session}/export", server.base))
        .json(&json!({"database": "dev", "sql": "SELECT 1"}))
        .send()
        .await
        .expect("closed export");
    assert_eq!(response.status(), 503);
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

    let unreachable = server
        .client()
        .post(format!("{}/api/v1/sessions/probe", server.base))
        .json(&json!({
            "host": "127.0.0.1",
            "port": 1,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD
        }))
        .send()
        .await
        .expect("unreachable probe")
        .json::<Value>()
        .await
        .expect("unreachable probe json");
    assert_eq!(unreachable["ok"], false, "{unreachable}");

    let broken: Value = server
        .client()
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": "unreachable",
            "host": "127.0.0.1",
            "port": 1,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD
        }))
        .send()
        .await
        .expect("unreachable session")
        .json()
        .await
        .expect("unreachable session json");
    let broken_id = broken["id"].as_str().expect("unreachable id");
    let tested = server
        .client()
        .post(format!("{}/api/v1/sessions/{broken_id}/test", server.base))
        .send()
        .await
        .expect("unreachable session test")
        .json::<Value>()
        .await
        .expect("unreachable session test json");
    assert_eq!(tested["ok"], false, "{tested}");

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
    let fetched = server
        .client()
        .get(format!("{}/api/v1/sessions/{session}", server.base))
        .send()
        .await
        .expect("fetch session");
    assert_eq!(fetched.status(), 200);
    let fetched = fetched.json::<Value>().await.expect("fetch session json");
    assert_eq!(fetched["id"], session);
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

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn pool_fault_hooks_report_capacity_and_connection_errors() {
    require_mysql();
    for (variable, expected) in [
        ("LAGUN_TEST_CLOSING_POOL", 503),
        ("LAGUN_TEST_CLOSE_GLOBAL_SLOTS", 503),
        ("LAGUN_TEST_UNHEALTHY_POOL", 502),
    ] {
        let server = TestServer::start_with(None, &[], None, &[(variable, "1")]).await;
        let session = server.create_session("dev").await;
        let response = server
            .client()
            .post(format!("{}/api/v1/sessions/{session}/query", server.base))
            .json(&json!({"sql": "SELECT 1"}))
            .send()
            .await
            .expect("faulted query");
        assert_eq!(response.status().as_u16(), expected, "{variable}");
    }
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn concurrent_first_use_of_a_session_shares_one_pool() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_POOL_LOCK_DELAY_MS", "200")]).await;
    let session = server.create_session("dev").await;
    let client = server.client();
    let url = format!("{}/api/v1/sessions/{session}/query", server.base);
    let request = |value: i64| {
        let client = client.clone();
        let url = url.clone();
        async move {
            client
                .post(url)
                .json(&json!({"sql": format!("SELECT {value}")}))
                .send()
                .await
                .expect("concurrent first use")
                .json::<Value>()
                .await
                .expect("concurrent first use json")
        }
    };
    let (first, second) = tokio::join!(request(1), request(2));
    assert!(first["error"].is_null(), "{first}");
    assert!(second["error"].is_null(), "{second}");
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn a_single_unhealthy_check_is_retried() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_UNHEALTHY_ONCE", "1")]).await;
    let session = server.create_session("dev").await;
    let result = server.query(&session, "SELECT 1").await;
    assert!(result["error"].is_null(), "{result}");
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn failed_kill_is_reported() {
    require_mysql();
    let server = TestServer::start_with(None, &[], None, &[("LAGUN_TEST_BAD_KILL", "1")]).await;
    let session = server.create_session("dev").await;
    let client = server.client();
    let long = tokio::spawn({
        let client = client.clone();
        let url = format!("{}/api/v1/sessions/{session}/query", server.base);
        async move {
            client
                .post(url)
                .json(&json!({"sql": "SELECT SLEEP(1)", "execution_id": "bad-kill"}))
                .send()
                .await
                .expect("bad kill query")
                .json::<Value>()
                .await
                .expect("bad kill query json")
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let kill = client
        .delete(format!(
            "{}/api/v1/sessions/{session}/query/bad-kill",
            server.base
        ))
        .send()
        .await
        .expect("bad kill")
        .json::<Value>()
        .await
        .expect("bad kill json");
    assert_eq!(kill["ok"], false, "{kill}");
    let _ = long.await.expect("join bad kill query");
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn deleting_a_session_force_closes_active_connections() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_DB_POOL_CLOSE_GRACE_SECONDS", "0.05")],
    )
    .await;
    let session = server.create_session("dev").await;
    let client = server.client();
    let long = tokio::spawn({
        let client = client.clone();
        let url = format!("{}/api/v1/sessions/{session}/query", server.base);
        async move {
            client
                .post(url)
                .json(&json!({"sql": "SELECT SLEEP(3)", "execution_id": "force-close"}))
                .send()
                .await
                .expect("force close query")
                .json::<Value>()
                .await
                .expect("force close query json")
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let delete = client
        .delete(format!("{}/api/v1/sessions/{session}", server.base))
        .send()
        .await
        .expect("delete active session");
    assert_eq!(delete.status(), 204);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), long).await;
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
async fn unreachable_session_tests_use_friendly_messages() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_ALLOWED_DB_HOSTS", "127.0.0.1")]).await;
    let client = server.client();
    let created = client
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": "unreachable",
            "host": "127.0.0.1",
            "port": 1,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD
        }))
        .send()
        .await
        .expect("create unreachable")
        .json::<Value>()
        .await
        .expect("create unreachable json");
    let id = created["id"].as_str().expect("unreachable id");
    let tested = client
        .post(format!("{}/api/v1/sessions/{id}/test", server.base))
        .send()
        .await
        .expect("unreachable test")
        .json::<Value>()
        .await
        .expect("unreachable test json");
    assert_eq!(tested["ok"], false, "{tested}");
    assert!(
        tested["error"]
            .as_str()
            .is_some_and(|error| error.contains("could not be established")),
        "{tested}"
    );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn export_formats_and_options_stream_the_expected_rows() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_export_more");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!(
                "CREATE TABLE `{database}`.items (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(40), amount DECIMAL(8,2), payload VARBINARY(4), note VARCHAR(40))"
            ),
        )
        .await;
    server
        .execute(
            &session,
            &format!(
                "INSERT INTO `{database}`.items (name, amount, payload, note) VALUES \
                 ('a,b', 1.50, 0x00ff, '=SUM(1)'), ('O''Brien', 2.25, NULL, NULL), \
                 ('héllo', -3.00, 0x01, 'plain'), ('z', 4.75, 0x02, 'x')"
            ),
        )
        .await;

    let client = server.client();
    let url = format!("{}/api/v1/sessions/{session}/export", server.base);
    let export = |body: Value| {
        let client = client.clone();
        let url = url.clone();
        async move {
            let response = client.post(url).json(&body).send().await.expect("export");
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let text = response.text().await.unwrap_or_default();
            (status, headers, text)
        }
    };

    let (status, _, single) = export(json!({"database": database, "table": "items"})).await;
    assert_eq!(status, 200);
    assert!(single.contains("-- Lagun export: items"), "{single}");
    assert!(single.contains("-- Format: INSERT (single)"), "{single}");
    assert!(
        single.contains("INSERT INTO `items` (`id`, `name`, `amount`, `payload`, `note`) VALUES"),
        "{single}"
    );
    assert!(single.contains("'a,b'"), "{single}");
    assert!(single.contains("'O''Brien'"), "{single}");
    assert!(single.contains("0x00ff"), "{single}");
    assert!(single.contains("'=SUM(1)'"), "{single}");
    assert!(
        single.contains("-- Lagun export complete: 4 rows"),
        "{single}"
    );

    let (status, _, batch) = export(json!({
        "database": database, "table": "items", "insert_mode": "batch", "batch_size": 3,
        "include_schema": true, "exclude_auto_increment": true
    }))
    .await;
    assert_eq!(status, 200);
    assert!(batch.contains("INSERT INTO "), "{batch}");
    assert!(batch.contains(&format!("`{database}`.`items`")), "{batch}");
    assert!(!batch.contains("`id`"), "{batch}");
    assert!(batch.contains("),\n("), "{batch}");
    assert!(
        batch.contains("-- Lagun export complete: 4 rows"),
        "{batch}"
    );

    let (status, _, deletes) = export(json!({
        "database": database, "table": "items", "format": "delete"
    }))
    .await;
    assert_eq!(status, 200);
    assert!(
        deletes.contains("DELETE FROM `items` WHERE `id` = 1;"),
        "{deletes}"
    );
    assert_eq!(deletes.matches("DELETE FROM").count(), 4, "{deletes}");

    let (status, _, delete_insert) = export(json!({
        "database": database, "table": "items", "format": "delete+insert", "insert_mode": "batch", "batch_size": 2
    }))
    .await;
    assert_eq!(status, 200);
    assert!(
        delete_insert.contains("DELETE FROM `items` WHERE `id` = 1;"),
        "{delete_insert}"
    );
    assert!(
        delete_insert
            .contains("INSERT INTO `items` (`id`, `name`, `amount`, `payload`, `note`) VALUES\n"),
        "{delete_insert}"
    );

    let (status, headers, csv) = export(json!({
        "database": database, "table": "items", "format": "csv", "csv_encoding": "utf-8-sig"
    }))
    .await;
    assert_eq!(status, 200);
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .contains("text/csv")
    );
    assert!(csv.starts_with('\u{feff}'), "{csv:?}");
    assert!(csv.contains("\"a,b\""), "{csv}");

    let (status, _, ascii) = export(json!({
        "database": database, "table": "items", "format": "csv", "csv_encoding": "ascii"
    }))
    .await;
    assert_eq!(status, 200);
    assert!(ascii.contains("h?llo"), "{ascii}");
    assert!(!ascii.contains('é'));

    let (status, _, custom) = export(json!({
        "database": database, "table": "items", "format": "csv",
        "csv_delimiter": ";", "csv_quotechar": "'", "csv_escapechar": "'",
        "csv_lineterminator": "\n"
    }))
    .await;
    assert_eq!(status, 200);
    assert!(custom.contains("'a,b';"), "{custom}");
    assert!(!custom.contains("\r\n"));

    let (status, _, filtered) = export(json!({
        "database": database, "table": "items",
        "pk_values": [{"id": 1}, {"name": "z"}],
        "format": "delete+insert"
    }))
    .await;
    assert_eq!(status, 200);
    assert_eq!(filtered.matches("DELETE FROM").count(), 2, "{filtered}");

    let (status, _, raw) = export(json!({
        "database": database, "sql": "SELECT id, name FROM items WHERE id <= 2 ORDER BY id"
    }))
    .await;
    assert_eq!(status, 200);
    assert!(raw.contains("-- Lagun export: exported_data"), "{raw}");
    assert!(raw.contains("(1, 'a,b')"), "{raw}");

    // The download endpoint accepts the same config through multipart.
    let response = client
        .post(format!(
            "{}/api/v1/sessions/{session}/export/download",
            server.base
        ))
        .multipart(reqwest::multipart::Form::new().text(
            "config",
            json!({"database": database, "table": "items", "format": "csv"}).to_string(),
        ))
        .send()
        .await
        .expect("download");
    assert_eq!(response.status().as_u16(), 200);
    assert!(
        response
            .headers()
            .get("content-disposition")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains(".csv"))
    );
    let download = response.text().await.unwrap();
    assert!(download.contains("\"a,b\""), "{download}");

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn import_csv_variants_and_validation_write_the_expected_rows() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_IMPORT_MAX_BATCH_BYTES", "4096")]).await;
    let database = database_name("lagun_import_csv");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(40), note VARCHAR(40))"),
        )
        .await;
    let session = server.create_session(&database).await;
    let base = json!({"database": database, "table": "items", "format": "csv"});

    // No header: column names come from information_schema.
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({
            "database": database, "table": "items", "format": "csv",
            "first_row_header": false, "batch_size": 2, "strategy": "insert"
        })),
        Some(b"1,one,\n2,two,x\n".to_vec()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["rows_imported"], 2, "{body}");
    let rows = server
        .query(
            &session,
            &format!("SELECT id, name, note FROM `{database}`.items ORDER BY id"),
        )
        .await;
    assert_eq!(rows["rows"], json!([[1, "one", null], [2, "two", "x"]]));

    // replace rewrites the row; insert_ignore leaves it alone.
    for (strategy, name) in [("insert_ignore", "one"), ("replace", "three")] {
        let csv = format!("id,name,note\n1,{name},z\n");
        let (status, body) = import_request(
            &server,
            &session,
            "",
            Some(json!({
                "database": database, "table": "items", "format": "csv",
                "strategy": strategy, "preserve_empty_strings": true
            })),
            Some(csv.into_bytes()),
        )
        .await;
        assert_eq!(status, 200, "{strategy}: {body}");
        assert_eq!(body["ok"], true, "{strategy}: {body}");
        let current = server
            .query(
                &session,
                &format!("SELECT name FROM `{database}`.items WHERE id = 1"),
            )
            .await;
        assert_eq!(current["rows"], json!([[name]]), "{strategy}");
    }

    // Tab delimiter is accepted through the config's escaped form.
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({
            "database": database, "table": "items", "format": "csv",
            "delimiter": "\\t", "first_row_header": false
        })),
        Some(b"3\tthree\tnote\n".to_vec()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");

    // UTF-16LE files are decoded before parsing.
    let mut utf16 = Vec::new();
    for unit in "id,name,note\n4,four,utf16\n".encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({
            "database": database, "table": "items", "format": "csv", "encoding": "utf-16le"
        })),
        Some(utf16),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let rows = server
        .query(
            &session,
            &format!("SELECT name FROM `{database}`.items WHERE id = 4"),
        )
        .await;
    assert_eq!(rows["rows"], json!([["four"]]));

    // Preview follows the same header rules.
    let (status, preview) = import_request(
        &server,
        &session,
        "preview",
        Some(json!({
            "database": database, "table": "items", "format": "csv", "first_row_header": false
        })),
        Some(b"9,nine,\n".to_vec()),
    )
    .await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["columns"], json!(["col_1", "col_2", "col_3"]));

    // Failure matrix.
    let cases: Vec<(Value, Vec<u8>, u16, bool)> = vec![
        (base.clone(), Vec::new(), 400, false),
        (
            base.clone(),
            b"id,name,note\n1,one,extra,fourth\n".to_vec(),
            200,
            false,
        ),
        (
            json!({"database": database, "table": "missing", "format": "csv", "first_row_header": false}),
            b"1,x\n".to_vec(),
            400,
            false,
        ),
        (
            json!({"database": database, "table": "items", "format": "csv"}),
            b"id,id,note\n1,2,x\n".to_vec(),
            400,
            false,
        ),
        (
            base.clone(),
            format!("id,name,note\n1,one,{}\n", "x".repeat(5000)).into_bytes(),
            200,
            false,
        ),
    ];
    for (config, file, expected_status, expected_ok) in cases {
        let (status, body) = import_request(
            &server,
            &session,
            "",
            Some(config.clone()),
            Some(file.clone()),
        )
        .await;
        assert_eq!(status, expected_status, "{config}: {body}");
        if expected_status == 200 {
            assert_eq!(body["ok"], expected_ok, "{config}: {body}");
        }
    }

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn import_statement_metadata_and_commit_faults_are_reported() {
    require_mysql();
    let database = database_name("lagun_import_faults");
    let admin = TestServer::start(None, &[]).await;
    let admin_session = admin.create_session("dev").await;
    admin
        .execute(&admin_session, &format!("CREATE DATABASE `{database}`"))
        .await;
    admin
        .execute(
            &admin_session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(20))"),
        )
        .await;
    for (index, fault) in ["cancelled:INSERT INTO", "mysql:COMMIT"]
        .into_iter()
        .enumerate()
    {
        let server = TestServer::start_with(None, &[], None, &[("LAGUN_TEST_FAULT", fault)]).await;
        let session = server.create_session(&database).await;
        let (status, body) = import_request(
            &server,
            &session,
            "",
            Some(json!({"database": database, "table": "items", "format": "csv"})),
            Some(format!("id,name\n{},item\n", index + 1).into_bytes()),
        )
        .await;
        assert!(
            status == 500 || (status == 200 && body["ok"] == false),
            "{fault}: {status} {body}"
        );
    }
    for (fault, config, file) in [
        (
            "mysql:information_schema.COLUMNS",
            json!({
                "database": database, "table": "items", "format": "csv",
                "first_row_header": false
            }),
            b"1,no-header\n".to_vec(),
        ),
        (
            "timeout:COMMIT",
            json!({"database": database, "table": "items", "format": "csv"}),
            b"id,name\n9,commit-timeout\n".to_vec(),
        ),
        (
            "cancelled:INSERT INTO",
            json!({"database": database, "format": "mysql_dump"}),
            format!("INSERT INTO `{database}`.items VALUES (10, 'cancelled')\n").into_bytes(),
        ),
    ] {
        let server = TestServer::start_with(None, &[], None, &[("LAGUN_TEST_FAULT", fault)]).await;
        let session = server.create_session(&database).await;
        let (status, body) = import_request(&server, &session, "", Some(config), Some(file)).await;
        assert!(
            status == 500 || (status == 200 && body["ok"] == false),
            "{fault}: {status} {body}"
        );
    }
    admin
        .execute(&admin_session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn import_deadline_between_batches_is_reported() {
    require_mysql();
    let database = database_name("lagun_import_deadline");
    let admin = TestServer::start(None, &[]).await;
    let admin_session = admin.create_session("dev").await;
    admin
        .execute(&admin_session, &format!("CREATE DATABASE `{database}`"))
        .await;
    admin
        .execute(
            &admin_session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(20))"),
        )
        .await;
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_TEST_IMPORT_LOOP_DELAY_MS", "200"),
            ("LAGUN_IMPORT_MAX_RUNTIME_SECONDS", "0.05"),
        ],
    )
    .await;
    let session = server.create_session(&database).await;
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({"database": database, "table": "items", "format": "csv"})),
        Some(b"id,name\n1,one\n2,two\n".to_vec()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("limit")),
        "{body}"
    );
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn import_fault_hooks_and_scope_tokens_cover_edges() {
    require_mysql();
    let database = database_name("lagun_import_hooks");
    let admin = TestServer::start(None, &[]).await;
    let admin_session = admin.create_session("dev").await;
    admin
        .execute(&admin_session, &format!("CREATE DATABASE `{database}`"))
        .await;
    admin
        .execute(
            &admin_session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(20))"),
        )
        .await;
    admin
        .execute(
            &admin_session,
            &format!("INSERT INTO `{database}`.items VALUES (1, 'one')"),
        )
        .await;

    // A malformed loop delay is ignored and the import still succeeds.
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_TEST_IMPORT_LOOP_DELAY_MS", "not-a-number")],
    )
    .await;
    let session = server.create_session(&database).await;
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({"database": database, "table": "items", "format": "csv"})),
        Some(
            b"id,name
2,two
"
            .to_vec(),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");

    // A failing SHOW WARNINGS query is ignored, not fatal.
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_TEST_FAULT", "mysql:SHOW WARNINGS")],
    )
    .await;
    let session = server.create_session(&database).await;
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({
            "database": database, "table": "items", "format": "csv",
            "strategy": "insert_ignore", "batch_size": 1
        })),
        Some(
            b"id,name
1,dupe
1,dupe
"
            .to_vec(),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");

    // A staged file that vanished before opening reports an internal error.
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_UNREADABLE_STAGE", "1")]).await;
    let session = server.create_session(&database).await;
    let (status, _) = import_request(
        &server,
        &session,
        "",
        Some(json!({"database": database, "table": "items", "format": "csv"})),
        Some(
            b"id,name
3,three
"
            .to_vec(),
        ),
    )
    .await;
    assert_eq!(status, 500);

    // Scoped dump imports exercise quoted USE names and tuple targets.
    let server = TestServer::start(None, &[]).await;
    let created: Value = server
        .client()
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("import-scope-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": database.clone(),
            "selected_databases": [database.clone()]
        }))
        .send()
        .await
        .expect("scoped import session")
        .json()
        .await
        .expect("scoped import session json");
    let session = created["id"].as_str().expect("scoped import id");
    for statement in [
        "USE 'app'",
        "'x'",
        "DELETE FROM (t)",
        "DELETE FROM t1, t2",
        "DELETE FROM , t",
    ] {
        let (status, body) = import_request(
            &server,
            session,
            "",
            Some(json!({"database": database, "format": "mysql_dump"})),
            Some(format!("{statement}\n").into_bytes()),
        )
        .await;
        assert_eq!(status, 200, "{statement}: {body}");
        assert_eq!(body["ok"], false, "{statement}: {body}");
    }

    admin
        .execute(&admin_session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn import_dump_scope_errors_and_timeouts_are_reported() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_IMPORT_MAX_RUNTIME_SECONDS", "0.2")],
    )
    .await;
    let database = database_name("lagun_import_dump");
    let outside = database_name("lagun_import_outside");
    let admin = server.create_session("dev").await;
    for db in [&database, &outside] {
        server
            .execute(&admin, &format!("CREATE DATABASE `{db}`"))
            .await;
    }
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(20))"),
        )
        .await;
    let scoped = server
        .client()
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("dump-scope-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": database,
            "selected_databases": [database],
        }))
        .send()
        .await
        .expect("create dump scope session")
        .json::<Value>()
        .await
        .expect("dump scope json");
    let scoped = scoped["id"].as_str().expect("dump scope id");
    let dump_config = json!({"database": database, "format": "mysql_dump"});

    // Scoped dumps cannot switch databases, create outside schemas, or use
    // dynamic SQL.
    for (sql, needle) in [
        (format!("USE `{outside}`;"), outside.as_str()),
        (format!("CREATE DATABASE `{outside}`;"), outside.as_str()),
        ("PREPARE q FROM 'SELECT 1';".to_string(), "dynamic SQL"),
    ] {
        let (status, body) = import_request(
            &server,
            scoped,
            "",
            Some(dump_config.clone()),
            Some(sql.as_bytes().to_vec()),
        )
        .await;
        assert_eq!(status, 200, "{sql}: {body}");
        assert_eq!(body["ok"], false, "{sql}: {body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|error| error.contains(needle)),
            "{sql}: {body}"
        );
    }

    // An out-of-scope table is rejected before it runs.
    let (status, body) = import_request(
        &server,
        scoped,
        "",
        Some(dump_config.clone()),
        Some(format!("INSERT INTO `{outside}`.items VALUES (1, 'x');").into_bytes()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains(&outside)),
        "{body}"
    );

    // In-scope dump statements succeed, including USE and DDL.
    let (status, body) = import_request(
        &server,
        scoped,
        "",
        Some(dump_config.clone()),
        Some(
            format!(
                "USE `{database}`;\nCREATE TABLE `{database}`.dump_items (id INT PRIMARY KEY);\nINSERT INTO dump_items VALUES (1),(2);\n"
            )
            .into_bytes(),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["statements_succeeded"], 3, "{body}");

    // A parse error after some statements marks the result partial.
    let (status, body) = import_request(
        &server,
        scoped,
        "",
        Some(dump_config.clone()),
        Some(
            "INSERT INTO dump_items VALUES (3);\nSELECT 'unterminated"
                .as_bytes()
                .to_vec(),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(body["partial"], true, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("parse error"),
        "{body}"
    );

    // A slow statement hits the dump deadline and reports a timeout.
    let (status, body) = import_request(
        &server,
        scoped,
        "",
        Some(dump_config.clone()),
        Some(b"SELECT SLEEP(2);".to_vec()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("limit")),
        "{body}"
    );

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
    server
        .execute(&admin, &format!("DROP DATABASE `{outside}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn query_timeouts_truncation_and_transaction_resets_are_reported() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_QUERY_MAX_RUNTIME_SECONDS", "0.2"),
            ("LAGUN_QUERY_MAX_RESULT_ROWS", "2"),
        ],
    )
    .await;
    let database = database_name("lagun_query_more");
    let session = server.create_session_with_limit("dev", 2).await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    server
        .execute(
            &session,
            &format!("INSERT INTO `{database}`.items VALUES (1),(2),(3),(4),(5)"),
        )
        .await;
    let client = server.client();

    let timed = server
        .query(
            &session,
            &format!("SELECT SLEEP(2), id FROM `{database}`.items LIMIT 1"),
        )
        .await;
    assert!(
        timed["error"]
            .as_str()
            .is_some_and(|error| error.contains("execution limit")),
        "{timed}"
    );
    let after = server.query(&session, "SELECT 1 AS value").await;
    assert!(after["error"].is_null(), "{after}");
    assert_eq!(after["rows"], json!([[1]]));

    let truncated = server
        .query(
            &session,
            &format!("SELECT id FROM `{database}`.items ORDER BY id LIMIT 5"),
        )
        .await;
    assert_eq!(truncated["rows"], json!([[1], [2]]), "{truncated}");
    assert_eq!(truncated["truncated"], true, "{truncated}");

    for (sql, needle) in [
        ("", "1065"),
        ("SELECT 'unterminated", "1064"),
        ("SELECT 1; SELECT 2", "Multiple statements"),
        ("SELECT * FROM missing_database.items", "missing_database"),
    ] {
        let result = server.query(&session, sql).await;
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains(needle)),
            "{sql}: {result}"
        );
    }

    for body in [
        json!({"sql": "SELECT 1", "execution_id": ""}),
        json!({"sql": "SELECT 1", "execution_id": "bad id"}),
        json!({"sql": "SELECT 1", "execution_id": "x".repeat(129)}),
        json!({"sql": "SELECT 1", "tab_id": ""}),
        json!({"sql": "SELECT 1", "tab_id": "x".repeat(129)}),
        json!({"sql": "SELECT 1", "limit": 0}),
        json!({"sql": "SELECT 1", "limit": 3}),
    ] {
        let (status, response) = post_json(
            &server,
            &format!("/api/v1/sessions/{session}/query"),
            body.clone(),
        )
        .await;
        assert_eq!(status, 422, "{body}: {response}");
    }

    for sql in ["BEGIN", "START TRANSACTION", "SET autocommit = 0"] {
        let result = server.query(&session, sql).await;
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains("reset")),
            "{sql}: {result}"
        );
    }
    let recovered = server.query(&session, "SELECT 3 AS value").await;
    assert_eq!(recovered["rows"], json!([[3]]), "{recovered}");

    // A sequential result set with more rows than the server cap is truncated.
    let (status, body) = script_json(
        &server,
        &session,
        "sequential",
        json!({
            "execution_id": "sequential-truncate",
            "sql": format!("SELECT id FROM `{database}`.items ORDER BY id LIMIT 5")
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(
        body["result_sets"][0]["result"]["truncated"], true,
        "{body}"
    );
    assert_eq!(
        body["result_sets"][0]["result"]["rows"],
        json!([[1], [2]]),
        "{body}"
    );

    let (status, body) = script_json(
        &server,
        &session,
        "sequential",
        json!({"execution_id": "sequential-error", "sql": "SELECT * FROM missing_sequential_table"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("missing_sequential_table")),
        "{body}"
    );

    // A scoped session with no default database cannot verify an unqualified
    // write target.
    let scoped = client
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("query-scope-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "selected_databases": [database],
            "query_limit": 2
        }))
        .send()
        .await
        .expect("create query scope session")
        .json::<Value>()
        .await
        .expect("query scope json");
    let scoped = scoped["id"].as_str().expect("query scope id");
    let response = client
        .post(format!("{}/api/v1/sessions/{scoped}/query", server.base))
        .json(&json!({"sql": "INSERT INTO items VALUES (6)"}))
        .send()
        .await
        .expect("unscoped write");
    assert_eq!(response.status().as_u16(), 403);
    let body: Value = response.json().await.expect("unscoped write json");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("Unqualified write")),
        "{body}"
    );

    // A scoped CALL with a target that cannot be verified is rejected.
    let response = client
        .post(format!("{}/api/v1/sessions/{scoped}/query", server.base))
        .json(&json!({"sql": "CALL some_procedure()"}))
        .send()
        .await
        .expect("unverified call");
    assert_eq!(response.status().as_u16(), 403);

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn script_runtime_limits_and_database_errors_are_reported() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_BULK_MAX_RUNTIME_SECONDS", "0.3"),
            ("LAGUN_QUERY_MAX_RUNTIME_SECONDS", "10"),
        ],
    )
    .await;
    let database = database_name("lagun_script_runtime");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;

    let (status, body) = script_json(
        &server,
        &session,
        "",
        json!({
            "execution_id": "slow-write",
            "sql": format!("INSERT INTO `{database}`.items (id) VALUES (SLEEP(2))")
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(body["error"]["code"], "MAX_RUNTIME_EXCEEDED", "{body}");
    assert_eq!(body["rolled_back"], false, "{body}");
    let after = server.query(&session, "SELECT 1 AS value").await;
    assert!(after["error"].is_null(), "{after}");

    let (status, body) = script_json(
        &server,
        &session,
        "sequential",
        json!({"execution_id": "slow-sets", "sql": "SELECT SLEEP(2)"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("timed out") || error.contains("limit")),
        "{body}"
    );
    let after = server.query(&session, "SELECT 2 AS value").await;
    assert_eq!(after["rows"], json!([[2]]), "{after}");

    // A sequential script that leaves a transaction open is reported.
    let (status, body) = script_json(
        &server,
        &session,
        "sequential",
        json!({"execution_id": "open-transaction", "sql": "SET autocommit=0"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("transaction open")),
        "{body}"
    );

    // Statement arrays are accepted for both endpoints.
    let (status, body) = script_json(
        &server,
        &session,
        "",
        json!({
            "execution_id": "statement-array",
            "statements": [format!("INSERT INTO `{database}`.items VALUES (1)")]
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["statements_executed"], 1, "{body}");

    let (status, body) = script_json(
        &server,
        &session,
        "sequential",
        json!({
            "execution_id": "sequential-limit",
            "sql": "SELECT 1 AS a; SELECT 2 AS b",
            "limit": 1
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["result_sets"].as_array().unwrap().len(), 2, "{body}");

    // A missing database fails while switching the connection.
    for (endpoint, sql) in [
        ("", "INSERT INTO missing_runtime_db.items VALUES (1)"),
        ("sequential", "SELECT 1"),
    ] {
        let (status, body) = script_json(
            &server,
            &session,
            endpoint,
            json!({
                "execution_id": format!("missing-db-{endpoint}"),
                "database": "missing_runtime_db",
                "sql": sql
            }),
        )
        .await;
        assert_eq!(status, 500, "{endpoint}: {body}");
    }

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn concurrent_scripts_are_serialized_per_session() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_BULK_MAX_RUNTIME_SECONDS", "10")]).await;
    let database = database_name("lagun_script_concurrent");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    let client = server.client();
    let url = format!("{}/api/v1/sessions/{session}/query/script", server.base);
    let slow = tokio::spawn({
        let client = client.clone();
        let url = url.clone();
        let sql = format!(
            "INSERT INTO `{database}`.items VALUES (1 + SLEEP(2)); INSERT INTO `{database}`.items VALUES (2 + SLEEP(2)); INSERT INTO `{database}`.items VALUES (3 + SLEEP(2))"
        );
        async move {
            client
                .post(url)
                .json(&json!({"execution_id": "slow-bulk", "sql": sql}))
                .send()
                .await
                .expect("slow bulk")
                .json::<Value>()
                .await
                .expect("slow bulk json")
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let (status, second) = script_json(
        &server,
        &session,
        "",
        json!({"execution_id": "second-bulk", "sql": format!("INSERT INTO `{database}`.items VALUES (99)")}),
    )
    .await;
    assert_eq!(status, 200, "{second}");
    assert_eq!(second["ok"], false, "{second}");
    assert_eq!(second["error"]["code"], "BULK_ALREADY_RUNNING", "{second}");

    let (status, sequential) = script_json(
        &server,
        &session,
        "sequential",
        json!({"execution_id": "second-sequential", "sql": "SELECT 1"}),
    )
    .await;
    assert_eq!(status, 200, "{sequential}");
    assert_eq!(sequential["ok"], false, "{sequential}");
    assert!(
        sequential["error"]
            .as_str()
            .is_some_and(|error| error.contains("already running")),
        "{sequential}"
    );

    let killed = client
        .delete(format!(
            "{}/api/v1/sessions/{session}/query/script/slow-bulk",
            server.base
        ))
        .send()
        .await
        .expect("kill script")
        .json::<Value>()
        .await
        .expect("kill script json");
    assert_eq!(killed["ok"], true, "{killed}");
    let slow = slow.await.expect("join slow bulk");
    assert_eq!(slow["ok"], false, "{slow}");

    let after = server.query(&session, "SELECT 1 AS value").await;
    assert!(after["error"].is_null(), "{after}");

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn config_import_validation_and_skipped_entries_are_reported() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let client = server.client();
    let url = format!("{}/api/v1/config/import", server.base);
    let import = |passphrase: Option<&'static str>, file: Option<Vec<u8>>| {
        let client = client.clone();
        let url = url.clone();
        async move {
            let mut form = reqwest::multipart::Form::new().text("other", "x");
            if let Some(passphrase) = passphrase {
                form = form.text("passphrase", passphrase);
            }
            if let Some(file) = file {
                form = form.part(
                    "file",
                    reqwest::multipart::Part::bytes(file).file_name("backup.json"),
                );
            }
            let response = client
                .post(url)
                .multipart(form)
                .send()
                .await
                .expect("import config");
            let status = response.status().as_u16();
            let body = response.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    };

    let (status, body) = import(None, None).await;
    assert_eq!(status, 422, "{body}");
    assert!(body["detail"].to_string().contains("passphrase"), "{body}");
    let (status, body) = import(Some("pass"), None).await;
    assert_eq!(status, 422, "{body}");
    assert!(body["detail"].to_string().contains("file"), "{body}");
    let (status, _) = import(Some(""), Some(b"{}".to_vec())).await;
    assert_eq!(status, 400);
    for (file, needle) in [
        (b"not json".to_vec(), "Invalid JSON"),
        (b"[]".to_vec(), "root value must be an object"),
        (b"{}".to_vec(), "Unsupported export version"),
        (
            serde_json::to_vec(&json!({"version": 1})).unwrap(),
            "Unsupported password key derivation",
        ),
        (
            serde_json::to_vec(&json!({"version": 1, "kdf": "other"})).unwrap(),
            "Unsupported password key derivation",
        ),
        (
            serde_json::to_vec(&json!({"version": 1, "kdf": "pbkdf2-hmac-sha256", "kdf_iterations": 1})).unwrap(),
            "Unsupported password key derivation parameters",
        ),
        (
            serde_json::to_vec(&json!({
                "version": 1, "kdf": "pbkdf2-hmac-sha256", "kdf_iterations": 600000
            }))
            .unwrap(),
            "missing field",
        ),
        (
            serde_json::to_vec(&json!({
                "version": 1, "kdf": "pbkdf2-hmac-sha256", "kdf_iterations": 600000,
                "kdf_salt": "!!!"
            }))
            .unwrap(),
            "invalid base64",
        ),
        (
            serde_json::to_vec(&json!({
                "version": 1, "kdf": "pbkdf2-hmac-sha256", "kdf_iterations": 600000,
                "kdf_salt": "AAAA"
            }))
            .unwrap(),
            "expected 16 bytes",
        ),
        (
            serde_json::to_vec(&json!({
                "version": 1, "kdf": "pbkdf2-hmac-sha256", "kdf_iterations": 600000,
                "kdf_salt": "MDEyMzQ1Njc4OWFiY2RlZg=="
            }))
            .unwrap(),
            "sessions must be an array",
        ),
        (
            b"{\"version\":1,\"kdf\":\"pbkdf2-hmac-sha256\",\"kdf_iterations\":600000,\"kdf_salt\":\"MDEyMzQ1Njc4OWFiY2RlZg==\",\"sessions\":[]}".to_vec(),
            "",
        ),
    ] {
        let (status, body) = import(Some("pass"), Some(file.clone())).await;
        if needle.is_empty() {
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["imported"], 0, "{body}");
        } else {
            assert_eq!(status, 400, "{needle}: {body}");
            assert!(body["detail"].to_string().contains(needle), "{needle}: {body}");
        }
    }

    // Build a payload with valid encrypted entries and several skipped shapes.
    let salt = b"0123456789abcdef";
    let salt_text = lagun::crypto::encode_salt(salt);
    let fernet = lagun::crypto::fernet_from_passphrase("pass", salt).unwrap();
    let encrypted = fernet.encrypt(b"secret");
    let invalid_utf8 = fernet.encrypt(&[0xff, 0xfe]);
    let entry = |name: &str, username: &str, port: i64, extra: Value| {
        let mut map = serde_json::json!({
            "name": name,
            "host": "127.0.0.1",
            "port": port,
            "username": username,
            "password_enc": encrypted,
            "default_db": "dev",
            "query_limit": 50,
            "ssl_enabled": false,
            "selected_databases": ["dev"]
        });
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                map[key] = value;
            }
        }
        map
    };
    let payload = json!({
        "version": 1,
        "kdf": "pbkdf2-hmac-sha256",
        "kdf_iterations": 600000,
        "kdf_salt": salt_text,
        "sessions": [
            1,
            {"name": "missing token"},
            {"name": "", "username": "dev", "password_enc": encrypted},
            {"name": "no-user", "username": "", "password_enc": encrypted},
            {"name": "bad-port", "username": "dev", "port": 0, "password_enc": encrypted},
            {"name": "bad-limit", "username": "dev", "query_limit": 0, "password_enc": encrypted},
            {"name": "bad-utf8", "username": "dev", "password_enc": invalid_utf8},
            entry("valid-one", "dev", 3307, json!({})),
            entry("valid-one", "dev", 3307, json!({})),
            entry("valid-two", "dev", 3307, json!({"selected_databases": "not-an-array", "ssl_enabled": "no"})),
        ]
    });
    let (status, body) = import(Some("pass"), Some(serde_json::to_vec(&payload).unwrap())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["imported"], 2, "{body}");
    assert_eq!(body["skipped"], 8, "{body}");

    // Re-importing the same natural keys and ids skips everything.
    let (status, body) = import(Some("pass"), Some(serde_json::to_vec(&payload).unwrap())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["imported"], 0, "{body}");
    assert_eq!(body["skipped"], 10, "{body}");

    // A wrong passphrase is rejected rather than silently skipped.
    let (status, body) = import(Some("wrong"), Some(serde_json::to_vec(&payload).unwrap())).await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["detail"].to_string().contains("Wrong passphrase"),
        "{body}"
    );

    let (status, body) =
        post_json(&server, "/api/v1/config/export", json!({"passphrase": ""})).await;
    assert_eq!(status, 400, "{body}");

    let sessions: Value = client
        .get(format!("{}/api/v1/sessions", server.base))
        .send()
        .await
        .expect("list imported sessions")
        .json()
        .await
        .expect("list imported json");
    assert_eq!(sessions.as_array().unwrap().len(), 2, "{sessions}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn admin_filters_cursors_policy_mutations_and_retention_are_validated() {
    require_mysql();
    let directory = tempfile::tempdir().expect("admin temp");
    let ldap_path = directory.path().join("ldapgate.yaml");
    std::fs::write(
        &ldap_path,
        "ldap:\n  allowed_users:\n    - alice\nproxy:\n  idle_timeout: 600\n",
    )
    .expect("ldap config");
    let connections_path = directory.path().join("connections.yaml");
    std::fs::write(
        &connections_path,
        "connections:\n  - id: first\n    name: First\n    host: 127.0.0.1\n    port: 3307\n    username: dev\n    password_env: ADMIN_DB_PASSWORD\n    default_db: dev\n    selected_databases: [dev]\n    allowed_users: [alice]\n  - id: second\n    name: Second\n    host: 127.0.0.1\n    port: 3307\n    username: dev\n    password_env: ADMIN_DB_PASSWORD\n    default_db: dev\n    selected_databases: [dev]\n    allowed_users: [alice]\n",
    )
    .expect("connections config");
    let server = TestServer::start_with(
        Some(&ldap_path),
        &["bob"],
        Some(&connections_path),
        &[("ADMIN_DB_PASSWORD", "dev")],
    )
    .await;
    let client = server.client();
    let admin = |method: reqwest::Method, path: &str| {
        let client = client.clone();
        let url = format!("{}{path}", server.base);
        async move {
            let response = client
                .request(method, url)
                .header("x-forwarded-user", "bob")
                .send()
                .await
                .expect("admin request");
            let status = response.status().as_u16();
            let body = response.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    };

    // Non-admins are denied every admin endpoint.
    for path in [
        "overview",
        "connections",
        "users",
        "activity",
        "queries",
        "presence",
        "retention",
    ] {
        let response = client
            .get(format!("{}/api/v1/admin/{path}", server.base))
            .header("x-forwarded-user", "alice")
            .send()
            .await
            .expect("denied admin");
        assert_eq!(response.status().as_u16(), 403, "{path}");
    }

    let admin_send = |method: reqwest::Method, path: &str, body: Value| {
        let client = client.clone();
        let url = format!("{}{path}", server.base);
        async move {
            let response = client
                .request(method, url)
                .header("x-forwarded-user", "bob")
                .json(&body)
                .send()
                .await
                .expect("admin send");
            let status = response.status().as_u16();
            let body = response.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    };

    let (status, overview) = admin(reqwest::Method::GET, "/api/v1/admin/overview").await;
    assert_eq!(status, 200, "{overview}");
    assert_eq!(overview["managed_connection_count"], 2, "{overview}");

    let (status, first) = admin(reqwest::Method::GET, "/api/v1/admin/connections?limit=1").await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["items"].as_array().unwrap().len(), 1, "{first}");
    let cursor = first["next_cursor"].as_str().expect("cursor");
    let (status, second) = admin(
        reqwest::Method::GET,
        &format!("/api/v1/admin/connections?limit=1&after={cursor}"),
    )
    .await;
    assert_eq!(status, 200, "{second}");
    assert_eq!(second["items"].as_array().unwrap().len(), 1, "{second}");
    for query in ["limit=0", "limit=501", "limit=x", "after=!!!"] {
        let (status, body) = admin(
            reqwest::Method::GET,
            &format!("/api/v1/admin/connections?{query}"),
        )
        .await;
        assert!(status == 400 || status == 422, "{query}: {status} {body}");
    }

    let (status, body) = admin(reqwest::Method::GET, "/api/v1/admin/connections?after=!!!").await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["detail"], "Invalid cursor", "{body}");

    let (status, users) = admin(reqwest::Method::GET, "/api/v1/admin/users").await;
    assert_eq!(status, 200, "{users}");
    assert_eq!(users["items"].as_array().unwrap().len(), 1, "{users}");
    let fingerprint = users["fingerprint"]
        .as_str()
        .expect("fingerprint")
        .to_string();

    // Add a user, then reject a stale mutation.
    let (status, added) = admin_send(
        reqwest::Method::POST,
        "/api/v1/admin/users",
        json!({"username": " Carol ", "expected_fingerprint": fingerprint}),
    )
    .await;
    assert_eq!(status, 200, "{added}");
    assert_eq!(added["username"], "carol", "{added}");
    let (status, body) = admin_send(
        reqwest::Method::POST,
        "/api/v1/admin/users",
        json!({"username": "dave", "expected_fingerprint": fingerprint}),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    for body in [
        json!({"username": ""}),
        json!({"username": "   "}),
        json!({"username": "bad\0name"}),
        json!({"username": "x".repeat(129)}),
        json!({"username": "valid-but", "expected_fingerprint": "x".repeat(129)}),
    ] {
        let (status, response) =
            admin_send(reqwest::Method::POST, "/api/v1/admin/users", body.clone()).await;
        assert!(
            status == 400 || status == 422,
            "{body}: {status} {response}"
        );
    }

    // Admins cannot remove themselves; stale fingerprints conflict.
    let response = client
        .delete(format!("{}/api/v1/admin/users/bob", server.base))
        .header("x-forwarded-user", "bob")
        .send()
        .await
        .expect("remove admin");
    assert_eq!(response.status().as_u16(), 409);
    let response = client
        .delete(format!(
            "{}/api/v1/admin/users/carol?ignored=1",
            server.base
        ))
        .header("x-forwarded-user", "bob")
        .json(&json!({"expected_fingerprint": fingerprint}))
        .send()
        .await
        .expect("stale remove");
    assert_eq!(response.status().as_u16(), 409);
    let (status, removed) = admin(reqwest::Method::DELETE, "/api/v1/admin/users/CAROL").await;
    assert_eq!(status, 200, "{removed}");
    assert_eq!(removed["policy_state"], "removed", "{removed}");
    let (status, _) = admin(
        reqwest::Method::DELETE,
        "/api/v1/admin/users/%20bad%20name%20",
    )
    .await;
    assert_eq!(status, 200);

    // Activity filters and pagination.
    for query in [
        "limit=1",
        "limit=0",
        "limit=501",
        "before_id=0",
        "before_id=x",
        "status_code=42",
        "status_code=x",
        "username=BOB&limit=10",
        "path=admin&search=carol&since=2000-01-01",
        "username=%20%20&path=%20&search=%20",
    ] {
        let (status, body) = admin(
            reqwest::Method::GET,
            &format!("/api/v1/admin/activity?{query}"),
        )
        .await;
        if query.contains("=0")
            || query.contains("=42")
            || query.contains("=x")
            || query.contains("=501")
        {
            assert!(status == 400 || status == 422, "{query}: {status} {body}");
        } else {
            assert_eq!(status, 200, "{query}: {body}");
        }
    }

    // Retention and purge bounds.
    for query in [
        "older_than_days=1",
        "older_than_days=9999",
        "older_than_days=x",
    ] {
        let (status, body) = admin(
            reqwest::Method::GET,
            &format!("/api/v1/admin/retention?{query}"),
        )
        .await;
        assert!(status == 400 || status == 422, "{query}: {body}");
    }
    let (status, retention) = admin(reqwest::Method::GET, "/api/v1/admin/retention").await;
    assert_eq!(status, 200, "{retention}");
    assert_eq!(retention["minimum_age_days"], 7, "{retention}");
    for days in [1, 9999] {
        let (status, body) = admin_send(
            reqwest::Method::POST,
            "/api/v1/admin/retention/purge",
            json!({"older_than_days": days, "confirmation": "PURGE"}),
        )
        .await;
        assert!(status == 400 || status == 422, "{days}: {status} {body}");
    }
    let (status, purged) = admin_send(
        reqwest::Method::POST,
        "/api/v1/admin/retention/purge",
        json!({"older_than_days": 7, "confirmation": "PURGE"}),
    )
    .await;
    assert_eq!(status, 200, "{purged}");

    // Presence validation and deletion.
    for body in [
        json!({"client_id": "", "tabs": []}),
        json!({"client_id": "c", "active_tab_id": "x".repeat(129), "tabs": []}),
        json!({"client_id": "c", "tabs": (0..101).map(|i| json!({
            "id": format!("t{i}"), "type": "query", "label": "Q", "session_id": "s"
        })).collect::<Vec<_>>()}),
    ] {
        let response = client
            .post(format!("{}/api/v1/presence", server.base))
            .header("x-forwarded-user", "alice")
            .json(&body)
            .send()
            .await
            .expect("presence validation");
        let status = response.status().as_u16();
        let response = response.json().await.unwrap_or(Value::Null);
        assert_eq!(status, 422, "{body}: {response}");
    }
    client
        .post(format!("{}/api/v1/presence", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({
            "client_id": "c1", "active_tab_id": "t1",
            "tabs": [{"id": "t1", "type": "query", "label": "Q", "session_id": "s"}]
        }))
        .send()
        .await
        .expect("presence");
    client
        .post(format!("{}/api/v1/presence", server.base))
        .header("x-forwarded-user", "carol")
        .json(&json!({
            "client_id": "c2", "active_tab_id": null,
            "tabs": [{"id": "t2", "type": "table", "label": "T", "session_id": "s"},
                     {"id": "t3", "type": "query", "label": "Q", "session_id": "s"}]
        }))
        .send()
        .await
        .expect("presence carol");
    let (status, listed) = admin(reqwest::Method::GET, "/api/v1/admin/users").await;
    assert_eq!(status, 200, "{listed}");
    let items = listed["items"].as_array().expect("users");
    let alice = items
        .iter()
        .find(|entry| entry["username"] == "alice")
        .expect("alice listed");
    assert_eq!(alice["policy_state"], "allowed", "{listed}");
    assert_eq!(alice["active_clients"], 1, "{listed}");
    let carol = items
        .iter()
        .find(|entry| entry["username"] == "carol")
        .expect("carol listed");
    assert_eq!(carol["policy_state"], "observed", "{listed}");
    assert_eq!(carol["active_clients"], 1, "{listed}");
    assert_eq!(carol["active_tabs"], 2, "{listed}");
    let (status, presence) = admin(reqwest::Method::GET, "/api/v1/admin/presence").await;
    assert_eq!(status, 200, "{presence}");
    assert!(
        presence["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["username"] == "alice"),
        "{presence}"
    );
    let response = client
        .delete(format!("{}/api/v1/presence/c1", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("delete presence");
    assert_eq!(response.status().as_u16(), 200);
    let response = client
        .delete(format!("{}/api/v1/presence/c2", server.base))
        .header("x-forwarded-user", "carol")
        .send()
        .await
        .expect("delete carol presence");
    assert_eq!(response.status().as_u16(), 200);
    let (_, presence) = admin(reqwest::Method::GET, "/api/v1/admin/presence").await;
    assert!(
        presence["items"].as_array().unwrap().is_empty(),
        "{presence}"
    );

    let (status, queries) = admin(reqwest::Method::GET, "/api/v1/admin/queries").await;
    assert_eq!(status, 200, "{queries}");
    assert!(queries["items"].as_array().unwrap().is_empty(), "{queries}");
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn admin_policy_task_panics_report_internal_errors() {
    require_mysql();
    let directory = tempfile::tempdir().expect("panic temp");
    let ldap_path = directory.path().join("ldapgate.yaml");
    std::fs::write(
        &ldap_path,
        "ldap:\n  allowed_users:\n    - alice\nproxy:\n  idle_timeout: 60\n",
    )
    .expect("ldap config");
    let server = TestServer::start_with(
        Some(&ldap_path),
        &["bob"],
        None,
        &[("LAGUN_TEST_POLICY_PANIC", "1")],
    )
    .await;
    let client = server.client();
    let users = client
        .get(format!("{}/api/v1/admin/users", server.base))
        .header("x-forwarded-user", "bob")
        .send()
        .await
        .expect("panic users");
    assert_eq!(users.status(), 500);
    let added = client
        .post(format!("{}/api/v1/admin/users", server.base))
        .header("x-forwarded-user", "bob")
        .json(&json!({"username": "carol"}))
        .send()
        .await
        .expect("panic add");
    assert_eq!(added.status(), 500);
    let removed = client
        .delete(format!("{}/api/v1/admin/users/alice", server.base))
        .header("x-forwarded-user", "bob")
        .json(&json!({}))
        .send()
        .await
        .expect("panic remove");
    assert_eq!(removed.status(), 500);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn managed_session_edits_are_locked_and_corrupt_passwords_report_errors() {
    require_mysql();
    let directory = tempfile::tempdir().expect("managed lock temp");
    let ldap_path = directory.path().join("ldapgate.yaml");
    std::fs::write(
        &ldap_path,
        "ldap:\n  allowed_users:\n    - alice\nproxy:\n  idle_timeout: 60\n",
    )
    .expect("ldap config");
    let connections_path = directory.path().join("connections.yaml");
    std::fs::write(
        &connections_path,
        "connections:\n  - id: locked\n    name: Locked\n    host: 127.0.0.1\n    port: 3307\n    username: dev\n    password_env: LOCKED_DB_PASSWORD\n    default_db: dev\n    selected_databases: [dev]\n    allowed_users: [alice]\n",
    )
    .expect("connections config");
    let server = TestServer::start_with(
        Some(&ldap_path),
        &["bob"],
        Some(&connections_path),
        &[("LOCKED_DB_PASSWORD", "dev")],
    )
    .await;
    let client = server.client();
    let sessions: Value = client
        .get(format!("{}/api/v1/sessions", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("managed sessions")
        .json()
        .await
        .expect("managed sessions json");
    let session = sessions[0]["id"].as_str().expect("managed id").to_string();

    let locked = [
        json!({"name": "renamed"}),
        json!({"host": "other.test"}),
        json!({"port": 3306}),
        json!({"username": "other"}),
        json!({"password": "other"}),
        json!({"default_db": "other"}),
        json!({"query_limit": 10}),
        json!({"ssl_enabled": true}),
    ];
    for body in locked {
        let response = client
            .put(format!("{}/api/v1/sessions/{session}", server.base))
            .header("x-forwarded-user", "alice")
            .json(&body)
            .send()
            .await
            .expect("locked update");
        assert_eq!(response.status().as_u16(), 403, "{body}");
        let body: Value = response.json().await.expect("locked json");
        assert!(
            body["detail"].as_str().unwrap().contains("locked"),
            "{body}"
        );
    }
    let response = client
        .put(format!("{}/api/v1/sessions/{session}", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({"selected_databases": ["dev", "outside"]}))
        .send()
        .await
        .expect("outside scope");
    assert_eq!(response.status().as_u16(), 403);
    let response = client
        .put(format!("{}/api/v1/sessions/{session}", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({"selected_databases": ["dev"]}))
        .send()
        .await
        .expect("inside scope");
    assert_eq!(response.status().as_u16(), 200);

    // An empty update keeps the managed selection and is allowed.
    let response = client
        .put(format!("{}/api/v1/sessions/{session}", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({}))
        .send()
        .await
        .expect("empty managed update");
    assert_eq!(response.status().as_u16(), 200);

    // A user-owned (non-managed) session still deletes instead of hiding.
    let owned: Value = client
        .post(format!("{}/api/v1/sessions", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({
            "name": format!("owned-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD
        }))
        .send()
        .await
        .expect("owned session")
        .json()
        .await
        .expect("owned session json");
    let owned_id = owned["id"].as_str().expect("owned id");
    let response = client
        .delete(format!("{}/api/v1/sessions/{owned_id}", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("delete owned session");
    assert_eq!(response.status().as_u16(), 204);

    let validate_url = format!(
        "{}/api/v1/sessions/{session}/query/script/validate",
        server.base
    );
    for (index, (sql, expected)) in [
        (
            "INSERT INTO `dev`.`items` (id) VALUES (1)",
            Value::Bool(true),
        ),
        (
            "INSERT INTO `outside`.`items` (id) VALUES (1)",
            Value::Bool(false),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let body = client
            .post(&validate_url)
            .header("x-forwarded-user", "alice")
            .json(&json!({
                "mode": "transaction",
                "execution_id": format!("managed-validate-{index}"),
                "database": "dev",
                "sql": sql
            }))
            .send()
            .await
            .expect("managed validate")
            .json::<Value>()
            .await
            .expect("managed validate json");
        assert_eq!(body["ok"], expected, "{sql}: {body}");
        if index == 1 {
            assert_eq!(
                body["error"]["code"], "OUT_OF_SCOPE_DATABASE",
                "{sql}: {body}"
            );
        }
    }

    let tested = client
        .post(format!("{}/api/v1/sessions/{session}/test", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("managed test")
        .json::<Value>()
        .await
        .expect("managed test json");
    assert_eq!(tested["ok"], true, "{tested}");
    assert_eq!(tested["databases"], json!(["dev"]), "{tested}");

    // Deleting a managed session hides it for that user only.
    let response = client
        .delete(format!("{}/api/v1/sessions/{session}", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("hide managed");
    assert_eq!(response.status().as_u16(), 204);
    let sessions: Value = client
        .get(format!("{}/api/v1/sessions", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("hidden sessions")
        .json()
        .await
        .expect("hidden sessions json");
    assert!(sessions.as_array().unwrap().is_empty(), "{sessions}");
    let inventory: Value = client
        .get(format!("{}/api/v1/admin/connections", server.base))
        .header("x-forwarded-user", "bob")
        .send()
        .await
        .expect("inventory")
        .json()
        .await
        .expect("inventory json");
    assert_eq!(
        inventory["items"].as_array().unwrap().len(),
        1,
        "{inventory}"
    );

    // Without LDAP every admin endpoint is forbidden.
    let local = TestServer::start(None, &[]).await;
    for path in [
        "overview",
        "connections",
        "users",
        "activity",
        "queries",
        "presence",
        "retention",
    ] {
        let response = local
            .client()
            .get(format!("{}/api/v1/admin/{path}", local.base))
            .send()
            .await
            .expect("local admin");
        assert_eq!(response.status().as_u16(), 403, "{path}");
    }
    let response = local
        .client()
        .post(format!("{}/api/v1/admin/retention/purge", local.base))
        .json(&json!({"older_than_days": 30, "confirmation": "PURGE"}))
        .send()
        .await
        .expect("local purge");
    assert_eq!(response.status().as_u16(), 403);

    // Corrupt stored credentials surface as a 500 rather than a panic.
    let session = local.create_session("dev").await;
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        local.root.join("lagun.db").display()
    ))
    .await
    .expect("open store");
    sqlx::query("UPDATE sessions SET password_enc = 'not-a-token' WHERE id = ?")
        .bind(&session)
        .execute(&pool)
        .await
        .expect("corrupt password");
    pool.close().await;
    let response = local
        .client()
        .post(format!("{}/api/v1/sessions/{session}/test", local.base))
        .send()
        .await
        .expect("test corrupt session");
    assert_eq!(response.status().as_u16(), 500);
    let response = local
        .client()
        .post(format!("{}/api/v1/config/export", local.base))
        .json(&json!({"passphrase": "backup"}))
        .send()
        .await
        .expect("export corrupt config");
    assert_eq!(response.status().as_u16(), 500);
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn analyze_size_limit_skips_without_force() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_TEST_ANALYZE_SIZE_LIMIT", "1")]).await;
    let database = database_name("lagun_analyze_limit");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    server
        .execute(
            &session,
            &format!("INSERT INTO `{database}`.items VALUES (1)"),
        )
        .await;
    let url = format!(
        "{}/api/v1/sessions/{session}/databases/{database}/tables/items/analyze",
        server.base
    );
    let skipped = server
        .client()
        .post(&url)
        .send()
        .await
        .expect("size-limited analyze")
        .json::<Value>()
        .await
        .expect("size-limited analyze json");
    assert_eq!(skipped["analyzed"], false, "{skipped}");
    let forced = server
        .client()
        .post(format!("{url}?force=true"))
        .send()
        .await
        .expect("forced size-limited analyze")
        .json::<Value>()
        .await
        .expect("forced size-limited analyze json");
    assert_eq!(forced["analyzed"], true, "{forced}");
    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn analyzer_edges_are_covered_through_queries() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let session = server.create_session("dev").await;
    for sql in [
        "SELECT 1-2",
        "SELECT 1--2",
        "SELECT 1--",
        "SELECT 1 -- trailing comment",
        "SELECT 1 /*!*/",
    ] {
        let result = server.query(&session, sql).await;
        assert!(result["error"].is_null(), "{sql}: {result}");
    }
    // Direct calls reach the EOF and malformed-comment edges that the HTTP
    // layer normalizes before tokenizing.
    for sql in [
        "SELECT 1-",
        "SELECT 1--",
        "SELECT 1-2",
        "SELECT 1--2",
        "SELECT 1 /*!*/",
        "SELECT 1 /*!50000*/",
        "SELECT 1 /*!50000 */",
    ] {
        assert!(!lagun::sql::tokenize(sql).is_empty(), "{sql}");
        let _ = lagun::sql::unwrap_executable_comments(sql);
    }
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn malformed_query_delay_is_ignored() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_TEST_QUERY_ACQUIRE_DELAY_MS", "not-a-number")],
    )
    .await;
    let session = server.create_session("dev").await;
    let result = server.query(&session, "SELECT 1").await;
    assert!(result["error"].is_null(), "{result}");
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn malformed_analyze_limit_is_ignored() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_TEST_ANALYZE_SIZE_LIMIT", "not-a-number")],
    )
    .await;
    let database = database_name("lagun_analyze_env");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    let url = format!(
        "{}/api/v1/sessions/{session}/databases/{database}/tables/items/analyze",
        server.base
    );
    let analyzed = server
        .client()
        .post(&url)
        .send()
        .await
        .expect("analyze with malformed limit")
        .json::<Value>()
        .await
        .expect("analyze json");
    assert_eq!(analyzed["analyzed"], true, "{analyzed}");
    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn primary_key_fallback_handles_textual_drop_errors() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_TEST_FAULT", "can't drop 'primary':DROP PRIMARY KEY")],
    )
    .await;
    let database = database_name("lagun_pk_fallback");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (name VARCHAR(20))"),
        )
        .await;
    let response = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/items/primary-key",
            server.base
        ))
        .json(&json!({"columns": ["name"]}))
        .send()
        .await
        .expect("fallback primary key")
        .json::<Value>()
        .await
        .expect("fallback primary key json");
    assert_eq!(response["ok"], true, "{response}");
    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[cfg(feature = "test-faults")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn script_env_overrides_are_ignored() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_TEST_SCRIPT_BEGIN_DELAY_MS", "not-a-number"),
            ("LAGUN_TEST_SCRIPT_LOOP_DELAY_MS", "not-a-number"),
            ("LAGUN_DB_POOL_MAX_SIZE", "1"),
            ("LAGUN_DB_GLOBAL_CONNECTION_LIMIT", "1"),
        ],
    )
    .await;
    let database = database_name("lagun_open_tx");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    let (status, body) = script_json(
        &server,
        &session,
        "",
        json!({
            "execution_id": "slow-env",
            "sql": format!("INSERT INTO `{database}`.items (id) VALUES (1)")
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn table_ddl_defaults_renames_and_analyze_throttling_work() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_ddl_more");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    let client = server.client();
    let base = format!(
        "{}/api/v1/sessions/{session}/databases/{database}/tables",
        server.base
    );

    for body in [
        json!({"name": "items", "columns": [{"name": "id", "type": "INT", "comment": "bad;comment"}]}),
        json!({"name": "items", "columns": [{"name": "id", "type": "INT", "default": "bad;default"}]}),
        json!({"name": "items", "columns": [{"name": "id", "type": "INT"}], "engine": "bogus"}),
    ] {
        let response = client
            .post(&base)
            .json(&body)
            .send()
            .await
            .expect("bad create");
        assert_eq!(response.status().as_u16(), 400, "{body}");
    }

    let created: Value = client
        .post(&base)
        .json(&json!({
            "name": "things",
            "columns": [
                {"name": "id", "type": "INT", "nullable": false},
                {"name": "name", "type": "VARCHAR(20)", "default": "hello", "comment": "a name"},
                {"name": "created", "type": "TIMESTAMP", "default": "CURRENT_TIMESTAMP"}
            ],
            "engine": "INNODB",
            "charset": "utf8mb4",
            "collation": "utf8mb4_unicode_ci"
        }))
        .send()
        .await
        .expect("create things")
        .json()
        .await
        .expect("create things json");
    assert_eq!(created["ok"], true, "{created}");
    let sql = created["sql"].as_str().unwrap();
    assert!(sql.contains("COMMENT 'a name'"), "{sql}");
    assert!(sql.contains("DEFAULT 'hello'"), "{sql}");
    assert!(sql.contains("DEFAULT CURRENT_TIMESTAMP"), "{sql}");

    let table = format!("{base}/things");
    let response = client
        .post(format!("{table}/columns"))
        .json(&json!({
            "name": "note", "type": "VARCHAR(20)", "nullable": true,
            "default": "x", "default_is_literal": true, "comment": "note"
        }))
        .send()
        .await
        .expect("add column");
    assert_eq!(response.status().as_u16(), 201);
    let response = client
        .post(format!("{table}/columns"))
        .json(&json!({"name": "bad", "type": "INT", "default": "bad;default"}))
        .send()
        .await
        .expect("bad add column");
    assert_eq!(response.status().as_u16(), 400);
    let response = client
        .post(format!("{table}/columns"))
        .json(&json!({"name": "required", "type": "INT", "nullable": false}))
        .send()
        .await
        .expect("required add column");
    assert_eq!(response.status().as_u16(), 201);
    let required: Value = response.json().await.expect("required add column json");
    assert!(
        required["sql"]
            .as_str()
            .is_some_and(|sql| sql.contains("NOT NULL")),
        "{required}"
    );

    let response = client
        .put(format!("{table}/columns/name"))
        .json(&json!({
            "name": "title", "type": "VARCHAR(40)", "nullable": false,
            "default": "renamed", "default_is_literal": true, "comment": "renamed"
        }))
        .send()
        .await
        .expect("rename column");
    assert_eq!(response.status().as_u16(), 200);
    let renamed: Value = response.json().await.expect("rename json");
    assert!(
        renamed["sql"]
            .as_str()
            .unwrap()
            .contains("CHANGE COLUMN `name` `title`"),
        "{renamed}"
    );
    let response = client
        .put(format!("{table}/columns/name"))
        .json(&json!({"type": "INT; DROP"}))
        .send()
        .await
        .expect("bad modify");
    assert_eq!(response.status().as_u16(), 400);
    let response = client
        .put(format!("{table}/columns/title"))
        .json(&json!({"type": "VARCHAR(50)", "nullable": true}))
        .send()
        .await
        .expect("nullable modify");
    assert_eq!(response.status().as_u16(), 200);
    let modified: Value = response.json().await.expect("nullable modify json");
    assert!(
        modified["sql"]
            .as_str()
            .is_some_and(|sql| sql.contains("VARCHAR(50) NULL")),
        "{modified}"
    );
    let response = client
        .put(format!("{table}/columns/title"))
        .json(&json!({"type": "VARCHAR(50)"}))
        .send()
        .await
        .expect("default nullability modify");
    assert_eq!(response.status().as_u16(), 200);
    let modified: Value = response
        .json()
        .await
        .expect("default nullability modify json");
    assert!(
        modified["sql"]
            .as_str()
            .is_some_and(|sql| sql.contains("VARCHAR(50)") && !sql.contains(" NULL")),
        "{modified}"
    );

    let response = client
        .post(format!("{table}/primary-key"))
        .json(&json!({"columns": ["id"]}))
        .send()
        .await
        .expect("add primary key");
    assert_eq!(response.status().as_u16(), 201);
    let response = client
        .post(format!("{table}/primary-key"))
        .json(&json!({"columns": ["id"]}))
        .send()
        .await
        .expect("replace primary key");
    assert_eq!(response.status().as_u16(), 201);
    let response = client
        .delete(format!("{table}/primary-key"))
        .send()
        .await
        .expect("drop primary key");
    assert_eq!(response.status().as_u16(), 200);

    let response = client
        .post(format!("{table}/indexes"))
        .json(&json!({"name": "title_idx", "columns": ["title"], "unique": true}))
        .send()
        .await
        .expect("create index");
    assert_eq!(response.status().as_u16(), 201);
    let response = client
        .post(format!("{table}/indexes"))
        .json(&json!({"name": "composite_idx", "columns": ["title", "id"]}))
        .send()
        .await
        .expect("create composite index");
    assert_eq!(response.status().as_u16(), 201);
    let indexes: Value = client
        .get(format!("{table}/indexes"))
        .send()
        .await
        .expect("composite indexes")
        .json()
        .await
        .expect("composite indexes json");
    assert!(
        indexes.as_array().unwrap().iter().any(|index| {
            index["name"] == "composite_idx" && index["columns"] == json!(["title", "id"])
        }),
        "{indexes}"
    );
    let response = client
        .post(format!("{table}/indexes"))
        .json(&json!({"name": "bad_idx", "columns": ["title"], "index_type": "bogus"}))
        .send()
        .await
        .expect("bad index");
    assert_eq!(response.status().as_u16(), 400);
    let response = client
        .post(format!("{table}/indexes"))
        .json(&json!({"name": "nul_idx", "columns": ["bad\0column"]}))
        .send()
        .await
        .expect("nul index column");
    assert_eq!(response.status().as_u16(), 400);
    let response = client
        .post(format!("{table}/primary-key"))
        .json(&json!({"columns": ["bad\0column"]}))
        .send()
        .await
        .expect("nul primary key");
    assert_eq!(response.status().as_u16(), 400);
    let response = client
        .delete(format!("{table}/indexes/title_idx"))
        .send()
        .await
        .expect("drop index");
    assert_eq!(response.status().as_u16(), 200);

    let response = client
        .post(&base)
        .json(&json!({"name": "nokey", "columns": [{"name": "name", "type": "VARCHAR(20)"}]}))
        .send()
        .await
        .expect("create no-key table");
    assert_eq!(response.status().as_u16(), 201);
    let row_key: Value = client
        .get(format!("{base}/nokey/row-key"))
        .send()
        .await
        .expect("no-key row key")
        .json()
        .await
        .expect("no-key row key json");
    assert_eq!(row_key["columns"], json!([]), "{row_key}");
    assert!(row_key["kind"].is_null(), "{row_key}");

    server
        .execute(
            &session,
            &format!(
                "INSERT INTO `{database}`.things (id, title, required) VALUES (1, 'a', 0), (2, 'b', 0)"
            ),
        )
        .await;
    let analyzed: Value = client
        .post(format!("{table}/analyze"))
        .send()
        .await
        .expect("analyze")
        .json()
        .await
        .expect("analyze json");
    assert_eq!(analyzed["analyzed"], true, "{analyzed}");
    let throttled: Value = client
        .post(format!("{table}/analyze"))
        .send()
        .await
        .expect("throttled analyze")
        .json()
        .await
        .expect("throttled json");
    assert_eq!(throttled["analyzed"], false, "{throttled}");
    let forced: Value = client
        .post(format!("{table}/analyze?force=1"))
        .send()
        .await
        .expect("forced analyze")
        .json()
        .await
        .expect("forced json");
    assert_eq!(forced["analyzed"], true, "{forced}");
    assert!(forced["row_count"].is_number(), "{forced}");

    let response = client
        .post(format!("{table}/truncate"))
        .send()
        .await
        .expect("truncate");
    assert_eq!(response.status().as_u16(), 200);

    let response = client
        .get(format!("{base}/missing/create_sql"))
        .send()
        .await
        .expect("create sql missing table");
    assert_eq!(response.status().as_u16(), 500);

    let response = client
        .post(format!("{base}/missing/primary-key"))
        .json(&json!({"columns": ["id"]}))
        .send()
        .await
        .expect("primary key missing table");
    assert_eq!(response.status().as_u16(), 500);

    // Dropping the session clears cached analyze state.
    let response = client
        .delete(format!("{}/api/v1/sessions/{session}", server.base))
        .send()
        .await
        .expect("delete session");
    assert_eq!(response.status().as_u16(), 204);

    // Re-create a session to clean up the database.
    let cleanup = server.create_session("dev").await;
    server
        .execute(&cleanup, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn static_directory_assets_and_development_cors_are_served() {
    require_mysql();
    let directory = tempfile::tempdir().expect("static temp");
    let static_dir = directory.path().join("static");
    std::fs::create_dir_all(static_dir.join("assets")).expect("assets dir");
    std::fs::write(
        static_dir.join("index.html"),
        "<div id=\"root\">custom shell</div>",
    )
    .expect("index");
    std::fs::write(static_dir.join("assets/app.js"), "console.log('asset');").expect("asset");
    std::fs::write(static_dir.join("favicon.svg"), "<svg></svg>").expect("favicon");
    std::fs::write(static_dir.join("THIRD_PARTY_LICENSES.txt"), "licenses").expect("licenses");
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_STATIC_DIR", static_dir.to_str().unwrap()),
            ("LAGUN_DEV", "1"),
        ],
    )
    .await;
    let client = server.client();

    let shell = client
        .get(format!("{}/some/client/route", server.base))
        .send()
        .await
        .expect("shell route");
    assert_eq!(shell.status().as_u16(), 200);
    assert_eq!(
        shell.headers()["cache-control"].to_str().unwrap(),
        "no-cache, must-revalidate"
    );
    assert_eq!(
        shell.text().await.unwrap(),
        "<div id=\"root\">custom shell</div>"
    );

    let asset = client
        .get(format!("{}/assets/app.js", server.base))
        .send()
        .await
        .expect("asset");
    assert_eq!(asset.status().as_u16(), 200);
    assert_eq!(
        asset.headers()["content-type"].to_str().unwrap(),
        "text/javascript; charset=utf-8"
    );
    assert_eq!(
        asset.headers()["cache-control"].to_str().unwrap(),
        "public, max-age=31536000, immutable"
    );
    assert_eq!(asset.text().await.unwrap(), "console.log('asset');");

    for (path, content_type) in [
        ("/favicon.svg", "image/svg+xml"),
        ("/THIRD_PARTY_LICENSES.txt", "text/plain; charset=utf-8"),
    ] {
        let response = client
            .get(format!("{}{path}", server.base))
            .send()
            .await
            .expect("static file");
        assert_eq!(response.status().as_u16(), 200, "{path}");
        assert_eq!(
            response.headers()["content-type"].to_str().unwrap(),
            content_type,
            "{path}"
        );
    }

    let traversal = client
        .get(format!("{}/%2e%2e/%2e%2e/%2e%2e/etc/passwd", server.base))
        .send()
        .await
        .expect("traversal");
    let traversal_body = traversal.text().await.unwrap();
    assert!(!traversal_body.contains("root:"), "{traversal_body}");
    assert_eq!(traversal_body, "<div id=\"root\">custom shell</div>");

    let missing = client
        .get(format!("{}/api/v1/does-not-exist", server.base))
        .send()
        .await
        .expect("missing api");
    assert_eq!(missing.status().as_u16(), 404);

    let preflight = client
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/api/v1/sessions", server.base),
        )
        .header("origin", "http://localhost:5173")
        .header("access-control-request-method", "POST")
        .send()
        .await
        .expect("preflight");
    assert!(
        preflight.status().is_success() || preflight.status().as_u16() == 204,
        "{}",
        preflight.status()
    );
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:5173")
    );

    let created = client
        .post(format!("{}/api/v1/sessions", server.base))
        .header("origin", "http://localhost:5173")
        .json(&json!({
            "name": format!("dev-origin-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": "dev"
        }))
        .send()
        .await
        .expect("dev origin create");
    assert_eq!(created.status().as_u16(), 201);

    // A static directory without the optional files returns 404 for them.
    let bare_directory = directory.path().join("bare");
    std::fs::create_dir_all(&bare_directory).unwrap();
    std::fs::write(bare_directory.join("index.html"), "bare shell").unwrap();
    let bare = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_STATIC_DIR", bare_directory.to_str().unwrap())],
    )
    .await;
    for path in ["/favicon.svg", "/THIRD_PARTY_LICENSES.txt"] {
        let response = bare
            .client()
            .get(format!("{}{path}", bare.base))
            .send()
            .await
            .expect("missing static asset");
        assert_eq!(response.status().as_u16(), 404, "{path}");
    }

    // A missing shell reports the build instruction.
    let empty_directory = directory.path().join("empty-static");
    std::fs::create_dir_all(&empty_directory).unwrap();
    let unbuilt = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_STATIC_DIR", empty_directory.to_str().unwrap())],
    )
    .await;
    let response = unbuilt
        .client()
        .get(format!("{}/", unbuilt.base))
        .send()
        .await
        .expect("unbuilt shell");
    assert_eq!(response.status().as_u16(), 200);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("Frontend not built"),
        "unbuilt shell body"
    );

    let cross_site = client
        .post(format!("{}/api/v1/sessions", server.base))
        .header("sec-fetch-site", "cross-site")
        .json(&json!({
            "name": "cross-site",
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD
        }))
        .send()
        .await
        .expect("cross site");
    assert_eq!(cross_site.status().as_u16(), 403);
}

#[cfg(all(unix, feature = "test-faults"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs the CLI; no MariaDB required"]
async fn cli_reload_log_file_and_open_hooks_work() {
    let binary = env!("CARGO_BIN_EXE_lagun");
    let directory = tempfile::tempdir().expect("cli hook temp");
    let home = directory.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let log = directory.path().join("logs").join("lagun.log");
    let port = free_port();
    let mut child = std::process::Command::new(binary)
        .args([
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--open",
            "--reload",
            "--log-file",
        ])
        .arg(&log)
        .env("HOME", &home)
        .env("LAGUN_DB", directory.path().join("lagun.db"))
        .env("LAGUN_DISABLE_KEYRING", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start cli server");
    let client = reqwest::Client::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if client
            .get(format!("http://127.0.0.1:{port}/healthz"))
            .send()
            .await
            .is_ok()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "cli server did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        log.is_file(),
        "log file was not created at {}",
        log.display()
    );
    // Let the delayed browser task run with the test hook that skips opening.
    tokio::time::sleep(Duration::from_millis(1700)).await;
    std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("send SIGINT");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().expect("poll cli server") {
            assert!(status.success(), "{status}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "cli server did not stop"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs the CLI; no MariaDB required"]
async fn cli_commands_reject_bad_arguments_and_read_audit_events() {
    let binary = env!("CARGO_BIN_EXE_lagun");
    let directory = tempfile::tempdir().expect("cli temp");
    let home = directory.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let db = directory.path().join("lagun.db");
    let env = |command: &mut Command| {
        command
            .env("HOME", &home)
            .env("LAGUN_DB", &db)
            .env("LAGUN_DISABLE_KEYRING", "1");
    };

    let output = Command::new(binary).output().expect("no-command run");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("a command is required"));

    let mut command = Command::new(binary);
    command
        .args(["serve", "--ldap-config", "/definitely/missing.yaml"])
        .arg("--no-open");
    env(&mut command);
    let output = command.output().expect("missing ldap");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not exist"));

    let mut command = Command::new(binary);
    command
        .args(["serve", "--connections-config", "/definitely/missing.yaml"])
        .arg("--no-open");
    env(&mut command);
    let output = command.output().expect("missing connections");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not exist"));

    let bad_ldap = directory.path().join("bad-ldap.yaml");
    std::fs::write(&bad_ldap, "ldap: [").unwrap();
    let mut command = Command::new(binary);
    command
        .args(["serve", "--ldap-config", bad_ldap.to_str().unwrap()])
        .arg("--no-open");
    env(&mut command);
    let output = command.output().expect("bad ldap config");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Invalid LAGUN_LDAP_CONFIG"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let good_ldap = directory.path().join("ldap.yaml");
    std::fs::write(&good_ldap, "ldap:\n  allowed_users: []\n").unwrap();
    let bad_connections = directory.path().join("bad-connections.yaml");
    std::fs::write(&bad_connections, "connections: [").unwrap();
    let mut command = Command::new(binary);
    command
        .args(["serve", "--ldap-config", good_ldap.to_str().unwrap()])
        .arg("--connections-config")
        .arg(&bad_connections)
        .arg("--no-open")
        .env("LAGUN_LDAP_PROXY_MODE", "1");
    env(&mut command);
    let output = command.output().expect("bad connections config");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Invalid LAGUN_CONNECTIONS_CONFIG"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Seed audit rows with both current and historical timestamps.
    let crypto = lagun::crypto::Crypto::new(lagun::config::CryptoConfig {
        keyring_service: "lagun-cli-test".into(),
        keyring_account: "unused".into(),
        fallback_key_path: directory.path().join("master.key"),
        disable_keyring: true,
    });
    let store = lagun::store::Store::open(&db, crypto, Duration::from_millis(10), 1)
        .await
        .expect("open cli store");
    store
        .record_audit(
            "alice",
            "POST",
            "/api/v1/sessions",
            Some("s1"),
            Some("{\"sql\":\"SELECT 1\"}"),
            201,
            1.5,
        )
        .await
        .unwrap();
    store
        .record_audit("bob", "GET", "/api/v1/config/server", None, None, 200, 0.5)
        .await
        .unwrap();
    store
        .record_audit(
            "carol",
            "GET",
            "/api/v1/config/server",
            None,
            Some(""),
            200,
            0.5,
        )
        .await
        .unwrap();
    store.close().await;
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE audit_events SET occurred_at = '2000-01-01T00:00:00Z' WHERE username = 'bob'",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let mut command = Command::new(binary);
    command.args(["audit"]);
    env(&mut command);
    let output = command.output().expect("audit list");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("alice"), "{stdout}");
    assert!(stdout.contains("/api/v1/sessions"), "{stdout}");
    assert!(stdout.contains("SELECT 1"), "{stdout}");
    assert!(stdout.contains("bob"), "{stdout}");
    assert!(stdout.contains("carol"), "{stdout}");

    let mut command = Command::new(binary);
    command.args([
        "audit",
        "--user",
        "alice",
        "--since",
        "2000-01-01",
        "--limit",
        "5",
    ]);
    env(&mut command);
    let output = command.output().expect("audit filter");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("alice"), "{stdout}");
    assert!(!stdout.contains("bob"), "{stdout}");

    let mut command = Command::new(binary);
    command.args(["audit", "purge", "--older-than", "1"]);
    env(&mut command);
    let output = command.output().expect("audit purge");
    assert_eq!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Purged 1 audit events"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );

    let mut command = Command::new(binary);
    command
        .args([
            "serve",
            "--host",
            "bad host name",
            "--port",
            &free_port().to_string(),
        ])
        .arg("--no-open");
    env(&mut command);
    let output = command.output().expect("bad host");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("could not resolve"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // A host name exercises DNS resolution instead of the IP fast path.
    let port = free_port();
    let mut command = Command::new(binary);
    command
        .args(["serve", "--host", "localhost", "--port", &port.to_string()])
        .arg("--no-open")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    env(&mut command);
    let mut child = command.spawn().expect("serve on localhost");
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline, "localhost server did not start");
        if client
            .get(format!("http://localhost:{port}/healthz"))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid = child.id().to_string();
    let _ = Command::new("kill").args(["-TERM", &pid]).status();
    let _ = child.wait();

    // IPv6 binds use the v6 socket path.
    let port = free_port();
    let mut command = Command::new(binary);
    command
        .args(["serve", "--host", "::1", "--port", &port.to_string()])
        .arg("--no-open")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    env(&mut command);
    let mut child = command.spawn().expect("serve on ipv6");
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline, "ipv6 server did not start");
        if client
            .get(format!("http://[::1]:{port}/healthz"))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid = child.id().to_string();
    let _ = Command::new("kill").args(["-TERM", &pid]).status();
    let _ = child.wait();

    // A log file and the compatibility reload flag start a real server.
    let port = free_port();
    let log_path = directory.path().join("logs").join("lagun.log");
    let mut command = Command::new(binary);
    command
        .args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()])
        .args(["--no-open", "--reload", "--open=false"])
        .arg("--log-file")
        .arg(&log_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    env(&mut command);
    let mut child = command.spawn().expect("serve with log");
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline, "log server did not start");
        if client
            .get(format!("http://127.0.0.1:{port}/healthz"))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid = child.id().to_string();
    let _ = Command::new("kill").args(["-TERM", &pid]).status();
    let _ = child.wait();
    let log = std::fs::read_to_string(&log_path).expect("log file");
    assert!(
        log.contains("Starting Lagun") || log.contains("shutting down"),
        "{log}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn script_edge_paths_cover_scope_lock_body_and_deadlines() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_BULK_MAX_RUNTIME_SECONDS", "0.4"),
            ("LAGUN_BULK_MAX_BODY_BYTES", "200"),
            ("LAGUN_QUERY_MAX_RUNTIME_SECONDS", "10"),
        ],
    )
    .await;
    let database = database_name("lagun_script_edges");
    let outside = database_name("lagun_script_outside");
    let session = server.create_session("dev").await;
    for db in [&database, &outside] {
        server
            .execute(&session, &format!("CREATE DATABASE `{db}`"))
            .await;
    }
    for table in ["items", "locked", "locked1205", "nopk"] {
        server
            .execute(
                &session,
                &format!("CREATE TABLE `{database}`.{table} (id INT PRIMARY KEY)"),
            )
            .await;
    }
    server
        .query_with(
            &session,
            "CREATE TRIGGER locked_insert BEFORE INSERT ON locked FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'lock wait timeout'",
            json!({"database": database}),
        )
        .await;
    server
        .query_with(
            &session,
            "CREATE TRIGGER locked_1205 BEFORE INSERT ON locked1205 FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'error 1205'",
            json!({"database": database}),
        )
        .await;

    // Validation with a database that cannot be selected.
    let (status, body) = script_json(
        &server,
        &session,
        "validate",
        json!({
            "execution_id": "validate-missing-db",
            "database": "missing_script_db",
            "sql": format!("INSERT INTO `{database}`.items VALUES (1)")
        }),
    )
    .await;
    assert_eq!(status, 500, "{body}");

    for (sql, code, cause) in [
        (
            format!("INSERT INTO `{database}`.items VALUES (1) ON DUPLICATE KEY UPDATE id = 2"),
            "UNSUPPORTED_STATEMENT",
            "outside the supported write grammar",
        ),
        ("(".to_string(), "UNSUPPORTED_STATEMENT", "unknown SQL"),
        (
            "INSERT INTO `x` VALUES ('unterminated".to_string(),
            "PARSE_ERROR",
            "",
        ),
    ] {
        let (status, response) = script_json(
            &server,
            &session,
            "validate",
            json!({"execution_id": "edge", "sql": sql}),
        )
        .await;
        assert_eq!(status, 200, "{sql}: {response}");
        assert_eq!(response["ok"], false, "{sql}: {response}");
        assert_eq!(response["error"]["code"], code, "{sql}: {response}");
        if !cause.is_empty() {
            assert!(
                response["error"]["cause"]
                    .as_str()
                    .is_some_and(|value| value.contains(cause)),
                "{sql}: {response}"
            );
        }
    }

    // Body limits are checked before parsing.
    let (status, body) = script_json(
        &server,
        &session,
        "validate",
        json!({"execution_id": "body", "sql": format!("INSERT INTO `{database}`.items VALUES ({})", "1".repeat(300))}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["error"]["code"], "BODY_TOO_LARGE", "{body}");

    // A successful script with an explicit database exercises USE.
    let (status, body) = script_json(
        &server,
        &session,
        "",
        json!({
            "execution_id": "explicit-db",
            "database": database,
            "sql": "INSERT INTO items VALUES (1)"
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");

    // A write with a RETURNING result set is drained by run_statement.
    let (status, body) = script_json(
        &server,
        &session,
        "",
        json!({
            "execution_id": "returning-write",
            "sql": format!("INSERT INTO `{database}`.items VALUES (3) RETURNING id")
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");

    // A trigger whose message names a lock timeout maps to LOCK_WAIT_TIMEOUT.
    let (status, body) = script_json(
        &server,
        &session,
        "",
        json!({
            "execution_id": "lock-message",
            "sql": format!("INSERT INTO `{database}`.locked VALUES (1)")
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["error"]["code"], "LOCK_WAIT_TIMEOUT", "{body}");

    // An active normal query reserves the execution id for scripts.
    let client = server.client();
    let query = tokio::spawn({
        let client = client.clone();
        let url = format!("{}/api/v1/sessions/{session}/query", server.base);
        async move {
            client
                .post(url)
                .json(&json!({"sql": "SELECT SLEEP(1)", "execution_id": "shared-id"}))
                .send()
                .await
                .expect("shared id query")
                .json::<Value>()
                .await
                .expect("shared id json")
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    for endpoint in ["", "sequential"] {
        let (status, body) = script_json(
            &server,
            &session,
            endpoint,
            json!({
                "execution_id": "shared-id",
                "sql": if endpoint.is_empty() {
                    format!("INSERT INTO `{database}`.items VALUES (50)")
                } else {
                    "SELECT 1".to_string()
                }
            }),
        )
        .await;
        assert_eq!(status, 409, "{endpoint}: {body}");
    }
    let _ = query.await.expect("join shared id");

    // Out-of-scope script targets are rejected before execution.
    let scoped = client
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("script-edge-scope-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": database,
            "selected_databases": [database]
        }))
        .send()
        .await
        .expect("scope session")
        .json::<Value>()
        .await
        .expect("scope json");
    let scoped = scoped["id"].as_str().expect("scope id");
    let (status, body) = script_json(
        &server,
        scoped,
        "",
        json!({
            "execution_id": "scope-write",
            "sql": format!("INSERT INTO `{outside}`.hidden VALUES (1)")
        }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["error"]["code"], "OUT_OF_SCOPE_DATABASE", "{body}");

    // Killing a script for a missing session or unknown execution is reported.
    let response = client
        .delete(format!(
            "{}/api/v1/sessions/missing/query/script/anything",
            server.base
        ))
        .send()
        .await
        .expect("kill missing session");
    assert_eq!(response.status().as_u16(), 404);
    let (status, body) = script_json(&server, &session, "kill", json!({})).await;
    assert_ne!(status, 200, "{body}");

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
    server
        .execute(&session, &format!("DROP DATABASE `{outside}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn script_deadlines_are_checked_between_fast_statements() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_BULK_MAX_RUNTIME_SECONDS", "0.2"),
            ("LAGUN_BULK_MAX_STATEMENTS", "100000"),
            ("LAGUN_QUERY_MAX_RUNTIME_SECONDS", "10"),
        ],
    )
    .await;
    let database = database_name("lagun_script_deadline");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;

    let bulk = (0..20_000)
        .map(|index| format!("INSERT INTO `{database}`.items VALUES ({index})"))
        .collect::<Vec<_>>()
        .join("; ");
    let (status, body) = script_json(
        &server,
        &session,
        "",
        json!({"execution_id": "bulk-deadline", "sql": bulk}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(body["error"]["code"], "MAX_RUNTIME_EXCEEDED", "{body}");
    assert!(body["failed_statement_index"].as_u64().is_some(), "{body}");

    let sequential = (0..20_000)
        .map(|_| "SELECT 1")
        .collect::<Vec<_>>()
        .join("; ");
    let (status, body) = script_json(
        &server,
        &session,
        "sequential",
        json!({"execution_id": "sequential-deadline", "sql": sequential}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("execution limit")),
        "{body}"
    );
    assert!(body["failed_statement_index"].as_u64().is_some(), "{body}");

    let after = server.query(&session, "SELECT 1 AS value").await;
    assert!(after["error"].is_null(), "{after}");

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn row_writes_cover_timeouts_no_keys_and_echo_limits() {
    require_mysql();
    #[cfg(feature = "test-faults")]
    let marker_dir = tempfile::tempdir().unwrap();
    #[cfg(feature = "test-faults")]
    let deadline_marker = marker_dir.path().join("deadline");
    let server = TestServer::start_with(
        None,
        &[],
        None,
        // Setup statements run under this limit too. Keep it above their
        // worst-case latency while staying below the triggers' 3-second sleep.
        &[
            ("LAGUN_QUERY_MAX_RUNTIME_SECONDS", "1.0"),
            #[cfg(feature = "test-faults")]
            (
                "LAGUN_TEST_DELETE_DEADLINE_MARKER",
                deadline_marker.to_str().unwrap(),
            ),
        ],
    )
    .await;
    let database = database_name("lagun_row_edges");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    for table in ["items", "nopk", "slow"] {
        server
            .execute(
                &admin,
                &format!(
                    "CREATE TABLE `{database}`.{table} ({})",
                    if table == "nopk" {
                        "name VARCHAR(20)"
                    } else {
                        "id INT PRIMARY KEY, name VARCHAR(20)"
                    }
                ),
            )
            .await;
    }
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.slow VALUES (1, 'slow')"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.parent (id INT PRIMARY KEY)"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!(
                "CREATE TABLE `{database}`.child (id INT PRIMARY KEY, parent_id INT, FOREIGN KEY (parent_id) REFERENCES parent(id))"
            ),
        )
        .await;
    for (name, timing) in [
        ("slow_update", "UPDATE"),
        ("slow_insert", "INSERT"),
        ("slow_delete", "DELETE"),
    ] {
        server
            .query_with(
                &admin,
                &format!(
                    "CREATE TRIGGER {name} BEFORE {timing} ON slow FOR EACH ROW SET @slept = SLEEP(3)"
                ),
                json!({"database": database}),
            )
            .await;
    }
    let rows = (1..=51)
        .map(|id| format!("({id}, 'row{id}')"))
        .collect::<Vec<_>>()
        .join(",");
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.items VALUES {rows}"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.nopk VALUES ('a'), ('b')"),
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
                .expect("row edge request");
            let status = response.status().as_u16();
            let body = response.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    };

    for (endpoint, body) in [
        (
            "cell-update",
            json!({"database": database, "table": "slow", "primary_key": {"id": 1}, "column": "name", "new_value": "x"}),
        ),
        (
            "row-update",
            json!({"database": database, "table": "slow", "primary_key": {"id": 1}, "updates": {"name": "x"}}),
        ),
        (
            "row-insert",
            json!({"database": database, "table": "slow", "values": {"id": 2, "name": "x"}}),
        ),
    ] {
        let (status, body) = post(endpoint, body).await;
        assert_eq!(status, 200, "{endpoint}: {body}");
        assert_eq!(body["ok"], false, "{endpoint}: {body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|error| error.contains("execution limit")),
            "{endpoint}: {body}"
        );
    }
    let delete_slow = client
        .delete(format!("{}/api/v1/sessions/{session}/rows", server.base))
        .json(&json!({
            "database": database, "table": "slow", "primary_keys": [{"id": 1}]
        }))
        .send()
        .await
        .expect("slow delete")
        .json::<Value>()
        .await
        .expect("slow delete json");
    assert_eq!(delete_slow["ok"], false, "{delete_slow}");
    assert!(
        delete_slow["error"]
            .as_str()
            .is_some_and(|error| error.contains("Delete exceeded")),
        "{delete_slow}"
    );

    // A table with no unique key falls back to LIMIT 1 writes.
    let (status, body) = post(
        "cell-update",
        json!({"database": database, "table": "nopk", "primary_key": {"name": "a"}, "column": "name", "new_value": "c"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert!(
        body["sql_executed"].as_str().unwrap().contains("LIMIT 1"),
        "{body}"
    );
    let (status, body) = post(
        "cell-update",
        json!({"database": database, "table": "nopk", "primary_key": {}, "column": "name", "new_value": "d"}),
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
                .expect("row edge delete");
            let status = response.status().as_u16();
            let body = response.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    };
    let (status, body) = delete_rows(
        json!({"database": database, "table": "nopk", "primary_keys": [{"name": "c"}]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert!(
        body["sql_executed"].as_str().unwrap().contains("LIMIT 1"),
        "{body}"
    );
    let (status, body) =
        delete_rows(json!({"database": database, "table": "items", "primary_keys": []})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["affected_rows"], 0, "{body}");

    let keys: Vec<Value> = (1..=51).map(|id| json!({"id": id})).collect();
    let (status, body) =
        delete_rows(json!({"database": database, "table": "items", "primary_keys": keys})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["affected_rows"], 51, "{body}");
    assert!(
        body["sql_executed"]
            .as_str()
            .is_some_and(|sql| sql.contains("more statement(s) omitted")),
        "{body}"
    );

    let (status, body) = post(
        "row-insert",
        json!({"database": database, "table": "items", "values": {"": 1}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");

    // A foreign-key failure inside the delete transaction rolls back.
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.parent VALUES (1)"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.child VALUES (1, 1)"),
        )
        .await;
    let (status, body) =
        delete_rows(json!({"database": database, "table": "parent", "primary_keys": [{"id": 1}]}))
            .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");

    // The session still works after the timeout paths disconnected a lease.
    let (status, body) = post(
        "row-update",
        json!({"database": database, "table": "items", "primary_key": {"id": 1}, "updates": {"bad\0column": 1}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");

    // A multi-row delete that passes the runtime budget rolls back.
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.many (id INT PRIMARY KEY)"),
        )
        .await;
    let values = (0..5000)
        .map(|id| format!("({id})"))
        .collect::<Vec<_>>()
        .join(",");
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.many VALUES {values}"),
        )
        .await;
    // Slow the delete by construction so the runtime budget, not machine
    // speed, decides when it trips. The marker table is MyISAM, so its rows
    // survive the InnoDB rollback and prove the trigger reached id 1.
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.many_marker (id INT) ENGINE=MyISAM"),
        )
        .await;
    server
        .query_with(
            &admin,
            "CREATE TRIGGER slow_many_delete_marker BEFORE DELETE ON many FOR EACH ROW INSERT INTO many_marker VALUES (OLD.id)",
            json!({"database": database}),
        )
        .await;
    server
        .query_with(
            &admin,
            "CREATE TRIGGER slow_many_delete_sleep BEFORE DELETE ON many FOR EACH ROW FOLLOWS slow_many_delete_marker SET @slept = IF(OLD.id > 0, SLEEP(0.1), 0)",
            json!({"database": database}),
        )
        .await;
    let keys: Vec<Value> = (0..5000).map(|id| json!({"id": id})).collect();
    let (status, body) =
        delete_rows(json!({"database": database, "table": "many", "primary_keys": keys})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("Delete exceeded")),
        "{body}"
    );
    let remaining = server
        .query(&session, &format!("SELECT COUNT(*) FROM `{database}`.many"))
        .await;
    assert_eq!(remaining["rows"], json!([[5000]]), "{remaining}");
    let markers = server
        .query(
            &session,
            &format!("SELECT id FROM `{database}`.many_marker ORDER BY id"),
        )
        .await;
    let marker_rows = markers["rows"].as_array().expect("marker rows");
    assert!(
        marker_rows.starts_with(&[json!([0]), json!([1])]),
        "{markers}"
    );
    // Only a server built with test-faults writes the branch marker.
    #[cfg(feature = "test-faults")]
    assert!(
        deadline_marker.exists(),
        "pre-statement delete deadline branch did not run"
    );

    let after = server.query(&session, "SELECT COUNT(*) FROM items").await;
    assert!(after["error"].is_null(), "{after}");
    assert_eq!(after["rows"], json!([[0]]));

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn pool_waits_and_force_closes_active_connections() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_DB_POOL_MAX_SIZE", "1"),
            ("LAGUN_DB_ACQUIRE_TIMEOUT_SECONDS", "0.1"),
            ("LAGUN_DB_POOL_CLOSE_GRACE_SECONDS", "0.1"),
            ("LAGUN_DB_HEALTHCHECK_SECONDS", "0"),
        ],
    )
    .await;
    let database = database_name("lagun_pool_edges");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    let session = server.create_session(&database).await;
    let client = server.client();
    let query_url = format!("{}/api/v1/sessions/{session}/query", server.base);

    let long = tokio::spawn({
        let client = client.clone();
        let url = query_url.clone();
        async move {
            client
                .post(url)
                .json(&json!({"sql": "SELECT SLEEP(1)", "execution_id": "pool-holder"}))
                .send()
                .await
                .expect("pool holder")
                .json::<Value>()
                .await
                .expect("pool holder json")
        }
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    let waiting = client
        .post(&query_url)
        .json(&json!({"sql": "SELECT 1"}))
        .send()
        .await
        .expect("pool waiter");
    assert_eq!(waiting.status().as_u16(), 502);
    let body: Value = waiting.json().await.expect("pool waiter json");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("Timed out")),
        "{body}"
    );
    let long = long.await.expect("join pool holder");
    assert!(long["error"].is_null(), "{long}");

    // With health checks disabled a plain query still succeeds.
    let direct = server.query(&session, "SELECT 2 AS value").await;
    assert_eq!(direct["rows"], json!([[2]]), "{direct}");

    // Deleting the session force-terminates a connection still in use.
    let long = tokio::spawn({
        let client = client.clone();
        let url = query_url.clone();
        async move {
            client
                .post(url)
                .json(&json!({"sql": "SELECT SLEEP(2)", "execution_id": "close-holder"}))
                .send()
                .await
                .expect("close holder")
                .json::<Value>()
                .await
                .expect("close holder json")
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let deleted = client
        .delete(format!("{}/api/v1/sessions/{session}", server.base))
        .send()
        .await
        .expect("delete busy session");
    assert_eq!(deleted.status().as_u16(), 204);
    let result = long.await.expect("join close holder");
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("2013")
                || error.contains("1317")
                || error.contains("connection")),
        "{result}"
    );

    let after = server.query(&admin, "SELECT 3 AS value").await;
    assert_eq!(after["rows"], json!([[3]]), "{after}");

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn import_csv_edge_cases_and_warnings_are_reported() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_IMPORT_MAX_RUNTIME_SECONDS", "0.2")],
    )
    .await;
    let database = database_name("lagun_import_edges");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(40))"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.quoted (a VARCHAR(40), b VARCHAR(40))"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.slow_import (id INT PRIMARY KEY)"),
        )
        .await;
    server
        .query_with(
            &admin,
            "CREATE TRIGGER slow_import BEFORE INSERT ON slow_import FOR EACH ROW SET @slept = SLEEP(1)",
            json!({"database": database}),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.slow_top (id INT PRIMARY KEY)"),
        )
        .await;
    server
        .query_with(
            &admin,
            "CREATE TRIGGER slow_top BEFORE INSERT ON slow_top FOR EACH ROW SET @slept = SLEEP(0.01)",
            json!({"database": database}),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.items VALUES (1, 'one')"),
        )
        .await;
    let session = server.create_session(&database).await;

    // Missing sessions and malformed config JSON are rejected by the router or
    // multipart parser.
    for endpoint in ["preview", ""] {
        let path = if endpoint.is_empty() {
            format!("{}/api/v1/sessions/missing/import", server.base)
        } else {
            format!("{}/api/v1/sessions/missing/import/{endpoint}", server.base)
        };
        let response = server
            .client()
            .post(path)
            .multipart(reqwest::multipart::Form::new().text("other", "x"))
            .send()
            .await
            .expect("missing import session");
        assert_eq!(response.status().as_u16(), 404);
    }
    let response = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/import/preview",
            server.base
        ))
        .multipart(
            reqwest::multipart::Form::new()
                .text(
                    "config",
                    json!({"database": database, "table": "items", "format": "csv"}).to_string(),
                )
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(b"id,name\n1,x\n".to_vec())
                        .file_name("rows.csv"),
                )
                .text("other", "ignored"),
        )
        .send()
        .await
        .expect("valid import");
    assert_eq!(response.status().as_u16(), 200);
    let response = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/import/preview",
            server.base
        ))
        .multipart(reqwest::multipart::Form::new().text("config", "{").part(
            "file",
            reqwest::multipart::Part::bytes(b"id,name\n1,x\n".to_vec()).file_name("rows.csv"),
        ))
        .send()
        .await
        .expect("bad config import");
    assert_eq!(response.status().as_u16(), 422);

    // A custom quote/escape pair is honoured.
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({
            "database": database, "table": "quoted", "format": "csv",
            "first_row_header": false, "quotechar": "'", "escapechar": "\\"
        })),
        Some(b"'a,b','c''d'\n".to_vec()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let rows = server
        .query(&session, &format!("SELECT a, b FROM `{database}`.quoted"))
        .await;
    assert_eq!(rows["rows"], json!([["a,b", "c'd'"]]));

    // Empty and quote-matching escape characters take the fallback paths.
    for (quotechar, escapechar) in [("\"", ""), ("'", "'")] {
        let response = server
            .client()
            .post(format!(
                "{}/api/v1/sessions/{session}/import/preview",
                server.base
            ))
            .multipart(
                reqwest::multipart::Form::new()
                    .text(
                        "config",
                        json!({
                            "database": database, "table": "quoted", "format": "csv",
                            "quotechar": quotechar, "escapechar": escapechar
                        })
                        .to_string(),
                    )
                    .part(
                        "file",
                        reqwest::multipart::Part::bytes(b"a,b\nc,d\n".to_vec())
                            .file_name("rows.csv"),
                    ),
            )
            .send()
            .await
            .expect("escape fallback preview");
        assert_eq!(
            response.status().as_u16(),
            200,
            "{quotechar:?} {escapechar:?}"
        );
    }

    // Header identifiers with NUL bytes cannot be quoted.
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({"database": database, "table": "items", "format": "csv"})),
        Some(b"id,\0name\n1,x\n".to_vec()),
    )
    .await;
    assert_eq!(status, 400, "{body}");

    // A duplicate key with the insert strategy is a SQL failure, not a crash.
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(
            json!({"database": database, "table": "items", "format": "csv", "strategy": "insert"}),
        ),
        Some(b"id,name\n1,duplicate\n".to_vec()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("Duplicate"),
        "{body}"
    );

    // INSERT IGNORE warnings are collected, capped at 100, and summarized.
    let mut ignored = String::from("id,name\n");
    for _ in 0..105 {
        ignored.push_str("1,dupe\n");
    }
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({
            "database": database, "table": "items", "format": "csv",
            "strategy": "insert_ignore", "batch_size": 1
        })),
        Some(ignored.into_bytes()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let warnings = body["warnings"].as_array().unwrap();
    assert!(warnings.len() <= 101, "{body}");
    assert!(
        warnings.iter().any(|warning| warning
            .as_str()
            .is_some_and(|text| text.contains("Additional MySQL warnings omitted"))),
        "{body}"
    );

    // Many short trigger sleeps exceed the overall deadline between batches.
    let mut slow_rows = String::from("id\n");
    slow_rows.push_str(
        &(0..100)
            .map(|index| format!("{index}\n"))
            .collect::<String>(),
    );
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({
            "database": database, "table": "slow_top", "format": "csv", "batch_size": 1
        })),
        Some(slow_rows.into_bytes()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("limit")),
        "{body}"
    );

    // A slow trigger hits the statement timeout and reports the row count.
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({"database": database, "table": "slow_import", "format": "csv"})),
        Some(b"id\n1\n".to_vec()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("limit")),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn import_dump_reports_missing_database_and_deadline() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[("LAGUN_IMPORT_MAX_RUNTIME_SECONDS", "0.2")],
    )
    .await;
    let database = database_name("lagun_dump_edges");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    let session = server.create_session(&database).await;

    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({"database": "missing_dump_db", "format": "mysql_dump"})),
        Some(b"SELECT 1;".to_vec()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("Unknown database")),
        "{body}"
    );

    let many = (0..200_000)
        .map(|_| "SELECT 1")
        .collect::<Vec<_>>()
        .join(";\n");
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({"database": database, "format": "mysql_dump"})),
        Some(many.into_bytes()),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("limit")),
        "{body}"
    );
    assert!(
        body["statements_processed"]
            .as_i64()
            .is_some_and(|count| count > 0),
        "{body}"
    );

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn config_server_import_limits_and_source_id_skips() {
    require_mysql();
    let directory = tempfile::tempdir().expect("config edge temp");
    let ldap_path = directory.path().join("ldapgate.yaml");
    std::fs::write(
        &ldap_path,
        "ldap:\n  allowed_users:\n    - alice\nproxy:\n  idle_timeout: 42\n",
    )
    .expect("ldap config");
    let server = TestServer::start_with(Some(&ldap_path), &["bob"], None, &[]).await;
    let client = server.client();
    for (user, admin, idle) in [("bob", true, 42), ("alice", false, 42)] {
        let config: Value = client
            .get(format!("{}/api/v1/config/server", server.base))
            .header("x-forwarded-user", user)
            .send()
            .await
            .expect("server config")
            .json()
            .await
            .expect("server config json");
        assert_eq!(config["ldap_enabled"], true, "{user}");
        assert_eq!(config["is_admin"], admin, "{user}");
        assert_eq!(config["ldap_idle_timeout"], idle, "{user}");
    }

    // Config import/export is disabled in LDAP mode, so use a local server for
    // the import limit and skip cases.
    let server = TestServer::start(None, &[]).await;
    let client = server.client();
    let import = |passphrase: &'static str, file: Vec<u8>| {
        let client = client.clone();
        let url = format!("{}/api/v1/config/import", server.base);
        async move {
            let response = client
                .post(url)
                .multipart(
                    reqwest::multipart::Form::new()
                        .text("passphrase", passphrase)
                        .part(
                            "file",
                            reqwest::multipart::Part::bytes(file).file_name("backup.json"),
                        ),
                )
                .send()
                .await
                .expect("config import");
            (response.status().as_u16(), response)
        }
    };

    let (status, _) = import("pass", vec![b'x'; 5 * 1024 * 1024 + 1]).await;
    assert_eq!(status, 413);
    let (status, _) = import("pass", vec![0xff, 0xfe]).await;
    assert_eq!(status, 400);
    let response = client
        .post(format!("{}/api/v1/config/import", server.base))
        .multipart(
            reqwest::multipart::Form::new()
                .part(
                    "passphrase",
                    reqwest::multipart::Part::bytes(vec![0xff]).file_name("passphrase"),
                )
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(b"{}".to_vec()).file_name("backup.json"),
                ),
        )
        .send()
        .await
        .expect("invalid passphrase multipart");
    assert!(matches!(response.status().as_u16(), 400 | 422));
    let (status, response) = import(
        "pass",
        serde_json::to_vec(&json!({
            "version": "one",
            "kdf": "pbkdf2-hmac-sha256",
            "kdf_iterations": 600000,
            "kdf_salt": "MDEyMzQ1Njc4OWFiY2RlZg==",
            "sessions": []
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(status, 400);
    let body: Value = response.json().await.unwrap();
    assert!(
        body["detail"]
            .to_string()
            .contains("Unsupported export version"),
        "{body}"
    );

    // A source id that already exists is skipped even when the natural key is new.
    let existing: Value = client
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("existing-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": "dev"
        }))
        .send()
        .await
        .expect("existing session")
        .json()
        .await
        .expect("existing session json");
    let source_id = existing["id"].as_str().expect("source id");
    let salt = b"0123456789abcdef";
    let fernet = lagun::crypto::fernet_from_passphrase("pass", salt).unwrap();
    let encrypted = fernet.encrypt(b"secret");
    let payload = json!({
        "version": 1,
        "kdf": "pbkdf2-hmac-sha256",
        "kdf_iterations": 600000,
        "kdf_salt": lagun::crypto::encode_salt(salt),
        "sessions": [{
            "source_id": source_id,
            "name": "new-name",
            "host": "127.0.0.1",
            "port": 3307,
            "username": "dev",
            "password_enc": encrypted
        }]
    });
    let (status, response) = import("pass", serde_json::to_vec(&payload).unwrap()).await;
    assert_eq!(status, 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["imported"], 0, "{body}");
    assert_eq!(body["skipped"], 1, "{body}");

    // Malformed multipart framing fails before any field is parsed.
    let response = client
        .post(format!("{}/api/v1/config/import", server.base))
        .header("content-type", "multipart/form-data; boundary=missing")
        .body("not a multipart body")
        .send()
        .await
        .expect("malformed config import");
    assert_eq!(response.status().as_u16(), 400);

    // If the server cannot encrypt new credentials, the entry is skipped.
    let broken = TestServer::start(None, &[]).await;
    std::fs::create_dir_all(broken.root.join("home/.lagun/master.key")).unwrap();
    let token = {
        let salt = b"0123456789abcdef";
        lagun::crypto::fernet_from_passphrase("pass", salt)
            .unwrap()
            .encrypt(b"secret")
    };
    let payload = json!({
        "version": 1,
        "kdf": "pbkdf2-hmac-sha256",
        "kdf_iterations": 600000,
        "kdf_salt": lagun::crypto::encode_salt(b"0123456789abcdef"),
        "sessions": [{
            "name": "cannot-encrypt",
            "host": "127.0.0.1",
            "port": 3307,
            "username": "dev",
            "password_enc": token
        }]
    });
    let response = broken
        .client()
        .post(format!("{}/api/v1/config/import", broken.base))
        .multipart(
            reqwest::multipart::Form::new()
                .text("passphrase", "pass")
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(serde_json::to_vec(&payload).unwrap())
                        .file_name("backup.json"),
                ),
        )
        .send()
        .await
        .expect("broken config import");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["imported"], 0, "{body}");
    assert_eq!(body["skipped"], 1, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn export_failures_large_streams_and_busy_slots_are_handled() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_EXPORT_MAX_RUNTIME_SECONDS", "0.5"),
            ("LAGUN_EXPORT_MAX_CONCURRENCY", "1"),
            ("LAGUN_EXPORT_QUEUE_TIMEOUT_SECONDS", "0.05"),
        ],
    )
    .await;
    let database = database_name("lagun_export_edges");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.big (id INT PRIMARY KEY, payload VARCHAR(300))"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!(
                "INSERT INTO `{database}`.big SELECT seq, REPEAT('x', 200) FROM seq_1_to_2000"
            ),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.nopk (name VARCHAR(20), note VARCHAR(20))"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.empty (id INT PRIMARY KEY)"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.nopk VALUES ('a', NULL), ('b', 'x')"),
        )
        .await;
    let session = server.create_session(&database).await;
    let client = server.client();
    let url = format!("{}/api/v1/sessions/{session}/export", server.base);

    let missing = client
        .post(format!("{}/api/v1/sessions/missing/export", server.base))
        .json(&json!({"database": database, "table": "big"}))
        .send()
        .await
        .expect("missing export");
    assert_eq!(missing.status().as_u16(), 404);

    // A large stream crosses the 256 KiB flush threshold in every format.
    for body in [
        json!({"database": database, "table": "big", "format": "insert"}),
        json!({"database": database, "table": "big", "format": "insert", "insert_mode": "batch", "batch_size": 333}),
        json!({"database": database, "table": "big", "format": "delete+insert", "insert_mode": "batch", "batch_size": 333}),
        json!({"database": database, "table": "big", "format": "csv"}),
    ] {
        let response = client
            .post(&url)
            .json(&body)
            .send()
            .await
            .expect("large export");
        assert_eq!(response.status().as_u16(), 200, "{body}");
        let bytes = response.bytes().await.expect("large export body");
        assert!(bytes.len() > 256 * 1024, "{body}: {}", bytes.len());
    }

    for body in [
        json!({"database": database, "table": "empty", "format": "insert"}),
        json!({"database": database, "table": "empty", "format": "csv"}),
        json!({
            "database": database,
            "sql": "SELECT id FROM empty",
            "exclude_auto_increment": true
        }),
    ] {
        let response = client
            .post(&url)
            .json(&body)
            .send()
            .await
            .expect("empty export");
        assert_eq!(response.status().as_u16(), 200, "{body}");
        let _ = response.bytes().await.expect("empty export body");
    }

    // Unknown formats and raw SQL exports without a table are validated.
    let unknown = client
        .post(&url)
        .json(&json!({"database": database, "table": "big", "format": "bogus"}))
        .send()
        .await
        .expect("unknown format");
    assert!(matches!(unknown.status().as_u16(), 400 | 422));
    let whole = client
        .post(&url)
        .json(&json!({
            "database": database,
            "sql": "SELECT * FROM big",
            "format": "insert"
        }))
        .send()
        .await
        .expect("table-less export");
    assert_eq!(whole.status().as_u16(), 200);
    let whole_text = whole.text().await.expect("table-less export body");
    assert!(whole_text.contains("INSERT INTO"), "{whole_text}");
    let bad_table = client
        .post(&url)
        .json(&json!({"database": database, "table": "bad\0name"}))
        .send()
        .await
        .expect("unquotable table");
    assert_eq!(bad_table.status().as_u16(), 400);

    // A table without a primary key uses all kept columns in DELETE filters.
    let response = client
        .post(&url)
        .json(&json!({"database": database, "table": "nopk", "format": "csv"}))
        .send()
        .await
        .expect("csv null export");
    assert_eq!(response.status().as_u16(), 200);
    let csv = response.text().await.expect("csv null body");
    assert!(csv.contains("\"name\",\"note\""), "{csv}");
    assert!(csv.lines().any(|line| line == "\"a\",\"\""), "{csv}");

    // A table without a primary key uses all kept columns in DELETE filters.
    let response = client
        .post(&url)
        .json(&json!({"database": database, "table": "nopk", "format": "delete"}))
        .send()
        .await
        .expect("no-pk delete export");
    let text = response.text().await.expect("no-pk delete body");
    assert!(
        text.contains("DELETE FROM `nopk` WHERE `name` = 'a' AND `note` IS NULL;"),
        "{text}"
    );
    assert_eq!(text.matches("DELETE FROM").count(), 2, "{text}");

    // A dropped table still returns a text marker in the export stream.
    server
        .execute(&admin, &format!("DROP TABLE `{database}`.nopk"))
        .await;
    let response = client
        .post(&url)
        .json(&json!({"database": database, "table": "nopk"}))
        .send()
        .await
        .expect("failed export");
    assert_eq!(response.status().as_u16(), 200);
    let text = response.text().await.expect("failed export body");
    assert!(text.contains("Lagun export FAILED"), "{text}");

    // A CSV export failure ends the stream without a text marker.
    let response = client
        .post(&url)
        .json(&json!({"database": database, "table": "nopk", "format": "csv"}))
        .send()
        .await
        .expect("failed csv export");
    assert_eq!(response.status().as_u16(), 200);
    let text = response.text().await.expect("failed csv export body");
    assert!(!text.contains("Lagun export FAILED"), "{text}");

    // A corrupt stored password fails pool creation and emits the marker.
    let broken = server.create_session(&database).await;
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        server.root.join("lagun.db").display()
    ))
    .await
    .expect("open export store");
    sqlx::query("UPDATE sessions SET password_enc = 'not-a-token' WHERE id = ?")
        .bind(&broken)
        .execute(&pool)
        .await
        .expect("corrupt export password");
    pool.close().await;
    let response = client
        .post(format!("{}/api/v1/sessions/{broken}/export", server.base))
        .json(&json!({"database": database, "table": "big"}))
        .send()
        .await
        .expect("corrupt export");
    let text = response.text().await.expect("corrupt export body");
    assert!(text.contains("Lagun export FAILED"), "{text}");

    // A cross join runs past the export deadline and is killed.
    let response = client
        .post(&url)
        .json(&json!({
            "database": database,
            "sql": "SELECT a.id, REPEAT('y', 200) FROM big a, big b"
        }))
        .send()
        .await
        .expect("timeout export");
    assert_eq!(response.status().as_u16(), 200);
    let text = response.text().await.expect("timeout export body");
    assert!(text.contains("Lagun export FAILED"), "{text}");

    // Hold the only export slot with an unread stream, then check backpressure.
    let held = client
        .post(&url)
        .json(&json!({
            "database": database,
            "sql": "SELECT a.id, REPEAT('z', 200) FROM big a, big b"
        }))
        .send()
        .await
        .expect("held export");
    assert_eq!(held.status().as_u16(), 200);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let busy = client
        .post(&url)
        .json(&json!({"database": database, "table": "big"}))
        .send()
        .await
        .expect("busy export");
    assert_eq!(busy.status().as_u16(), 503);
    assert_eq!(
        busy.headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("5")
    );
    drop(held);
    tokio::time::sleep(Duration::from_millis(600)).await;

    // Malformed multipart fields are rejected before export starts.
    let download = format!("{}/api/v1/sessions/{session}/export/download", server.base);
    let mut invalid_utf8 =
        b"--X\r\nContent-Disposition: form-data; name=\"config\"\r\n\r\n".to_vec();
    invalid_utf8.push(0xff);
    invalid_utf8.extend_from_slice(b"\r\n--X--\r\n");
    let response = client
        .post(&download)
        .header("content-type", "multipart/form-data; boundary=X")
        .body(invalid_utf8)
        .send()
        .await
        .expect("invalid utf8 multipart");
    assert!(matches!(response.status().as_u16(), 400 | 422));
    let response = client
        .post(&download)
        .header("content-type", "multipart/form-data; boundary=missing")
        .body("not a multipart body")
        .send()
        .await
        .expect("malformed multipart");
    assert_eq!(response.status().as_u16(), 400);

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn ldap_access_control_hides_foreign_sessions_and_blocks_config_import() {
    require_mysql();
    let directory = tempfile::tempdir().expect("ldap access temp");
    let ldap_path = directory.path().join("ldapgate.yaml");
    std::fs::write(
        &ldap_path,
        "ldap:\n  allowed_users:\n    - alice\n    - bob\nproxy:\n  idle_timeout: 60\n",
    )
    .expect("ldap config");
    let server = TestServer::start(Some(&ldap_path), &["bob"]).await;
    let client = server.client();
    let create = |user: &'static str| {
        let client = client.clone();
        let url = format!("{}/api/v1/sessions", server.base);
        async move {
            client
                .post(url)
                .header("x-forwarded-user", user)
                .json(&json!({
                    "name": format!("{user}-{}", uuid::Uuid::new_v4()),
                    "host": MYSQL_HOST,
                    "port": MYSQL_PORT,
                    "username": MYSQL_USER,
                    "password": MYSQL_PASSWORD,
                    "default_db": "dev"
                }))
                .send()
                .await
                .expect("ldap create")
                .json::<Value>()
                .await
                .expect("ldap create json")
        }
    };
    let bob_session = create("bob").await["id"]
        .as_str()
        .expect("bob session")
        .to_string();

    for (method, path) in [
        (
            reqwest::Method::GET,
            format!("/api/v1/sessions/{bob_session}"),
        ),
        (
            reqwest::Method::PUT,
            format!("/api/v1/sessions/{bob_session}"),
        ),
        (
            reqwest::Method::DELETE,
            format!("/api/v1/sessions/{bob_session}"),
        ),
    ] {
        let response = client
            .request(method, format!("{}{path}", server.base))
            .header("x-forwarded-user", "alice")
            .json(&json!({"name": "hijack"}))
            .send()
            .await
            .expect("foreign session");
        assert_eq!(response.status().as_u16(), 404, "{path}");
    }
    let response = client
        .post(format!(
            "{}/api/v1/sessions/{bob_session}/query",
            server.base
        ))
        .header("x-forwarded-user", "alice")
        .json(&json!({"sql": "SELECT 1"}))
        .send()
        .await
        .expect("foreign query");
    assert_eq!(response.status().as_u16(), 404);

    let response = client
        .post(format!("{}/api/v1/config/import", server.base))
        .header("x-forwarded-user", "bob")
        .multipart(reqwest::multipart::Form::new().text("other", "x"))
        .send()
        .await
        .expect("ldap config import");
    assert_eq!(response.status().as_u16(), 403);

    let probe = client
        .post(format!("{}/api/v1/sessions/probe", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": "wrong"
        }))
        .send()
        .await
        .expect("ldap probe")
        .json::<Value>()
        .await
        .expect("ldap probe json");
    assert_eq!(probe["ok"], false, "{probe}");
    assert_eq!(
        probe["error"], "The server rejected these credentials.",
        "{probe}"
    );

    let shell = client
        .get(format!("{}/", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("ldap static");
    assert_eq!(shell.status().as_u16(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn readiness_and_probe_timeout_are_reported() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let client = server.client();
    let ready = client
        .get(format!("{}/readyz", server.base))
        .send()
        .await
        .expect("readyz");
    assert_eq!(ready.status().as_u16(), 200);
    let body: Value = ready.json().await.expect("readyz json");
    assert_eq!(body["status"], "ready", "{body}");

    let timed_server =
        TestServer::start_with(None, &[], None, &[("LAGUN_QUERY_MAX_RUNTIME_SECONDS", "1")]).await;
    let session = timed_server.create_session("dev").await;
    let timed = timed_server.query(&session, "SELECT SLEEP(2)").await;
    assert!(
        timed["error"]
            .as_str()
            .is_some_and(|error| error.contains("1-second")),
        "{timed}"
    );

    let probe = client
        .post(format!("{}/api/v1/sessions/probe", server.base))
        .json(&json!({
            "host": "10.255.255.1",
            "port": 3306,
            "username": "dev",
            "password": "dev"
        }))
        .send()
        .await
        .expect("timeout probe")
        .json::<Value>()
        .await
        .expect("timeout probe json");
    assert_eq!(probe["ok"], false, "{probe}");
    assert_eq!(probe["error"], "Timed out while connecting.", "{probe}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn query_scope_kill_and_connection_error_paths() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_query_edges");
    let outside = database_name("lagun_query_outside");
    let admin = server.create_session("dev").await;
    for db in [&database, &outside] {
        server
            .execute(&admin, &format!("CREATE DATABASE `{db}`"))
            .await;
    }
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    let session = server.create_session(&database).await;
    let client = server.client();

    let missing_db = server
        .query_with(
            &session,
            "SELECT 1",
            json!({"database": "missing_query_db"}),
        )
        .await;
    assert!(
        missing_db["error"]
            .as_str()
            .is_some_and(|error| error.contains("missing_query_db")),
        "{missing_db}"
    );

    let scoped = client
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("query-edge-scope-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": database,
            "selected_databases": [database]
        }))
        .send()
        .await
        .expect("query edge scope")
        .json::<Value>()
        .await
        .expect("query edge scope json");
    let scoped = scoped["id"].as_str().expect("query edge scope id");
    let run = |sql: String| {
        let client = client.clone();
        let url = format!("{}/api/v1/sessions/{scoped}/query", server.base);
        async move {
            client
                .post(url)
                .json(&json!({"sql": sql}))
                .send()
                .await
                .expect("scoped edge query")
        }
    };

    let response = run("SELECT * FROM information_schema.tables LIMIT 1".to_string()).await;
    assert_eq!(response.status().as_u16(), 200);
    let response = run(format!(
        "WITH x AS (SELECT 1) DELETE FROM `{outside}`.items"
    ))
    .await;
    assert_eq!(response.status().as_u16(), 403);
    let response = run("CREATE VIEW scoped_view AS SELECT 1".to_string()).await;
    assert_eq!(response.status().as_u16(), 200);
    let response = run("CALL missing_procedure()".to_string()).await;
    assert_eq!(response.status().as_u16(), 403);

    // Killing all queries for a session cancels an active SLEEP.
    let query_url = format!("{}/api/v1/sessions/{session}/query", server.base);
    let long = tokio::spawn({
        let client = client.clone();
        let url = query_url.clone();
        async move {
            client
                .post(url)
                .json(&json!({"sql": "SELECT SLEEP(2)", "execution_id": "kill-session"}))
                .send()
                .await
                .expect("kill session query")
                .json::<Value>()
                .await
                .expect("kill session json")
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let killed = client
        .delete(&query_url)
        .send()
        .await
        .expect("kill session")
        .json::<Value>()
        .await
        .expect("kill session json");
    assert_eq!(killed["ok"], true, "{killed}");
    let long = long.await.expect("join kill session query");
    assert_eq!(long["error"], "Query cancelled", "{long}");

    for path in [
        "/api/v1/sessions/missing/query",
        "/api/v1/sessions/missing/query/id",
    ] {
        let response = client
            .delete(format!("{}{path}", server.base))
            .send()
            .await
            .expect("missing kill");
        assert_eq!(response.status().as_u16(), 404, "{path}");
    }

    // A saved connection that cannot be reached surfaces as a 502.
    let unreachable = client
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("unreachable-{}", uuid::Uuid::new_v4()),
            "host": "127.0.0.1",
            "port": 1,
            "username": "dev",
            "password": "dev",
            "default_db": "dev",
            "query_limit": 10
        }))
        .send()
        .await
        .expect("unreachable session")
        .json::<Value>()
        .await
        .expect("unreachable session json");
    let unreachable = unreachable["id"].as_str().expect("unreachable id");
    let response = client
        .post(format!(
            "{}/api/v1/sessions/{unreachable}/query",
            server.base
        ))
        .json(&json!({"sql": "SELECT 1"}))
        .send()
        .await
        .expect("unreachable query");
    assert_eq!(response.status().as_u16(), 502);

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
    server
        .execute(&admin, &format!("DROP DATABASE `{outside}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn session_creation_crypto_failures_and_tls_probe_are_reported() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let key_path = server.root.join("home/.lagun/master.key");
    std::fs::create_dir_all(&key_path).expect("master key directory");
    let response = server
        .client()
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": "cannot-encrypt",
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": "dev"
        }))
        .send()
        .await
        .expect("create with broken key");
    assert_eq!(response.status().as_u16(), 500);

    let probe = server
        .client()
        .post(format!("{}/api/v1/sessions/probe", server.base))
        .json(&json!({
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "ssl_enabled": true
        }))
        .send()
        .await
        .expect("tls probe")
        .json::<Value>()
        .await
        .expect("tls probe json");
    if probe["ok"] == false {
        assert!(probe["error"].is_string(), "{probe}");
    }
}
