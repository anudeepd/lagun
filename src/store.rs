//! SQLite metadata store: saved connections, per-user scope, audit events.
//!
//! The schema and `PRAGMA user_version` migrations are byte-compatible with the
//! Python server, so an existing `~/.lagun/lagun.db` opens in place.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::json;
use sqlx::Row;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use crate::crypto::Crypto;
use crate::crypto::CryptoError;
use crate::models::{AdminConnection, SessionCreate, SessionRead, SessionUpdate};

pub const SCHEMA_VERSION: i64 = 2;
pub const SESSION_READ_COLUMNS: &str = "id, name, host, port, username, default_db, query_limit, ssl_enabled, created_at, updated_at, selected_databases, managed_selected_databases, managed, is_default";

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    crypto: Crypto,
    pub path: std::path::PathBuf,
}

fn now_stored() -> String {
    let now = Utc::now();
    if now.timestamp_subsec_micros() == 0 {
        now.to_rfc3339_opts(SecondsFormat::Secs, false)
    } else {
        now.to_rfc3339_opts(SecondsFormat::Micros, false)
    }
}

pub fn parse_stored(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .map(|parsed| parsed.with_timezone(&Utc))
        .unwrap_or_else(|error| {
            tracing::warn!(%value, %error, "stored timestamp is invalid; using the Unix epoch");
            DateTime::<Utc>::UNIX_EPOCH
        })
}

fn parse_session(row: &sqlx::sqlite::SqliteRow) -> SessionRead {
    SessionRead {
        id: row.get("id"),
        name: row.get("name"),
        host: row.get("host"),
        port: row.get::<i64, _>("port").clamp(0, u16::MAX as i64) as u16,
        username: row.get("username"),
        default_db: row.get("default_db"),
        query_limit: row.get::<i64, _>("query_limit").max(1) as u64,
        ssl_enabled: row.get::<i64, _>("ssl_enabled") != 0,
        selected_databases: parse_databases(row.get::<Option<String>, _>("selected_databases")),
        managed_selected_databases: parse_databases(
            row.get::<Option<String>, _>("managed_selected_databases"),
        ),
        created_at: parse_stored(row.get::<String, _>("created_at").as_str()),
        updated_at: parse_stored(row.get::<String, _>("updated_at").as_str()),
        managed: row.get::<i64, _>("managed") != 0,
        is_default: row.get::<i64, _>("is_default") != 0,
    }
}

fn parse_databases(value: Option<String>) -> Vec<String> {
    value
        .filter(|text| !text.is_empty())
        .and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok())
        .unwrap_or_default()
}

impl Store {
    pub async fn open(
        path: &Path,
        crypto: Crypto,
        busy: Duration,
        max_connections: u32,
    ) -> StoreResult<Self> {
        if let Some(parent) = path.parent() {
            if let Err(error) = tokio::fs::create_dir_all(parent).await {
                tracing::warn!(path = %parent.display(), error = %error, "could not create the store directory");
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                            .await;
                }
            }
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(busy.max(Duration::from_millis(1000)))
            .foreign_keys(false);
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections.max(1))
            .min_connections(1)
            .acquire_timeout(busy + Duration::from_secs(1))
            .connect_with(options)
            .await?;
        let store = Self {
            pool,
            crypto,
            path: path.to_path_buf(),
        };
        store.migrate().await?;
        Ok(store)
    }

    async fn migrate(&self) -> StoreResult<()> {
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&self.pool)
            .await?;
        if version >= SCHEMA_VERSION {
            return Ok(());
        }
        let mut transaction = self.pool.begin().await?;
        if version < 1 {
            let statements = [
                "CREATE TABLE IF NOT EXISTS sessions (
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
                    managed_selected_databases TEXT NOT NULL DEFAULT '[]'
                )",
                "CREATE TABLE IF NOT EXISTS shared_session_access (
                    session_id TEXT NOT NULL,
                    username TEXT NOT NULL,
                    PRIMARY KEY (session_id, username)
                )",
                "CREATE TABLE IF NOT EXISTS hidden_shared_sessions (
                    session_id TEXT NOT NULL,
                    username TEXT NOT NULL,
                    PRIMARY KEY (session_id, username)
                )",
                "CREATE TABLE IF NOT EXISTS audit_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    occurred_at TEXT NOT NULL,
                    username TEXT NOT NULL,
                    method TEXT NOT NULL,
                    path TEXT NOT NULL,
                    session_id TEXT,
                    details TEXT,
                    status_code INTEGER NOT NULL,
                    duration_ms REAL NOT NULL
                )",
                "CREATE TABLE IF NOT EXISTS settings (
                    key   TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                )",
            ];
            for statement in statements {
                sqlx::query(statement).execute(&mut *transaction).await?;
            }
            let existing: Vec<String> = sqlx::query("PRAGMA table_info(sessions)")
                .fetch_all(&mut *transaction)
                .await?
                .into_iter()
                .map(|row| row.get::<String, _>("name"))
                .collect();
            for (column, definition) in [
                ("selected_databases", "TEXT NOT NULL DEFAULT '[]'"),
                ("owner_username", "TEXT"),
                ("managed", "INTEGER NOT NULL DEFAULT 0"),
                ("config_key", "TEXT"),
                ("is_default", "INTEGER NOT NULL DEFAULT 0"),
                ("managed_selected_databases", "TEXT NOT NULL DEFAULT '[]'"),
            ] {
                if !existing.iter().any(|name| name == column) {
                    sqlx::query(&format!(
                        "ALTER TABLE sessions ADD COLUMN {column} {definition}"
                    ))
                    .execute(&mut *transaction)
                    .await?;
                }
            }
            for index in [
                "CREATE UNIQUE INDEX IF NOT EXISTS sessions_config_key_unique ON sessions(config_key) WHERE config_key IS NOT NULL",
                "CREATE INDEX IF NOT EXISTS sessions_owner_username_idx ON sessions(owner_username)",
                "CREATE INDEX IF NOT EXISTS audit_events_occurred_at_idx ON audit_events(occurred_at)",
            ] {
                sqlx::query(index).execute(&mut *transaction).await?;
            }
            sqlx::query("PRAGMA user_version = 1")
                .execute(&mut *transaction)
                .await?;
        }
        // The early return above means a database that reaches here is still
        // below the current version, so the last migration always applies.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS session_user_scope (
                session_id          TEXT NOT NULL,
                username            TEXT NOT NULL,
                selected_databases  TEXT NOT NULL DEFAULT '[]',
                PRIMARY KEY (session_id, username)
            )",
        )
        .execute(&mut *transaction)
        .await?;
        sqlx::query("PRAGMA user_version = 2")
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    // -- reads -------------------------------------------------------------

    pub async fn list_sessions(&self) -> StoreResult<Vec<SessionRead>> {
        let rows = sqlx::query(&format!(
            "SELECT {SESSION_READ_COLUMNS} FROM sessions ORDER BY is_default DESC, name"
        ))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(parse_session).collect())
    }

    pub async fn list_sessions_for_user(&self, username: &str) -> StoreResult<Vec<SessionRead>> {
        let columns = SESSION_READ_COLUMNS
            .split(", ")
            .map(|column| format!("s.{column}"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(&format!(
            "SELECT DISTINCT {columns} FROM sessions s \
             LEFT JOIN shared_session_access a ON a.session_id = s.id AND a.username = ? \
             LEFT JOIN hidden_shared_sessions h ON h.session_id = s.id AND h.username = ? \
             WHERE s.owner_username = ? OR (s.managed = 1 AND a.username IS NOT NULL AND h.username IS NULL) \
             ORDER BY s.is_default DESC, s.name"
        ))
        .bind(username)
        .bind(username)
        .bind(username)
        .fetch_all(&self.pool)
        .await?;
        let mut sessions: Vec<SessionRead> = rows.iter().map(parse_session).collect();
        let managed_ids: Vec<String> = sessions
            .iter()
            .filter(|session| session.managed)
            .map(|session| session.id.clone())
            .collect();
        let scopes = self.user_scopes_bulk(&managed_ids, username).await?;
        for session in &mut sessions {
            if session.managed {
                session.selected_databases = scopes.get(&session.id).cloned().unwrap_or_default();
            }
        }
        Ok(sessions)
    }

    async fn user_scopes_bulk(
        &self,
        session_ids: &[String],
        username: &str,
    ) -> StoreResult<std::collections::HashMap<String, Vec<String>>> {
        if session_ids.is_empty() {
            return Ok(Default::default());
        }
        let placeholders = std::iter::repeat_n("?", session_ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let query = format!(
            "SELECT session_id, selected_databases FROM session_user_scope \
             WHERE username = ? AND session_id IN ({placeholders})"
        );
        let mut bound = sqlx::query(&query).bind(username);
        for id in session_ids {
            bound = bound.bind(id);
        }
        let rows = bound.fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.get::<String, _>("session_id"),
                    parse_databases(row.get::<Option<String>, _>("selected_databases")),
                )
            })
            .collect())
    }

    pub async fn get_session(
        &self,
        session_id: &str,
        acting: Option<&str>,
    ) -> StoreResult<Option<SessionRead>> {
        let row = sqlx::query(&format!(
            "SELECT {SESSION_READ_COLUMNS} FROM sessions WHERE id = ?"
        ))
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let mut session = parse_session(&row);
        if let Some(username) = acting
            && session.managed
        {
            session.selected_databases = self
                .user_scope(session_id, username)
                .await?
                .unwrap_or_default();
        }
        Ok(Some(session))
    }

    pub async fn get_session_raw(&self, session_id: &str) -> StoreResult<Option<SessionRead>> {
        self.get_session(session_id, None).await
    }

    async fn user_scope(
        &self,
        session_id: &str,
        username: &str,
    ) -> StoreResult<Option<Vec<String>>> {
        let row = sqlx::query(
            "SELECT selected_databases FROM session_user_scope \
             WHERE session_id = ? AND username = ?",
        )
        .bind(session_id)
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| parse_databases(row.get::<Option<String>, _>("selected_databases"))))
    }

    pub async fn get_session_password(&self, session_id: &str) -> StoreResult<Option<String>> {
        let row = sqlx::query("SELECT password_enc FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let encrypted: String = row.get("password_enc");
        let plaintext = self.crypto.decrypt_password(&encrypted).await?;
        Ok(Some(plaintext.to_string()))
    }

    pub async fn can_access_session(&self, session_id: &str, username: &str) -> StoreResult<bool> {
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM sessions s \
             LEFT JOIN shared_session_access a ON a.session_id=s.id AND a.username=? \
             LEFT JOIN hidden_shared_sessions h ON h.session_id=s.id AND h.username=? \
             WHERE s.id=? AND (s.owner_username=? OR (s.managed=1 AND a.username IS NOT NULL AND h.username IS NULL))",
        )
        .bind(username)
        .bind(username)
        .bind(session_id)
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.is_some())
    }

    pub async fn is_managed_session(&self, session_id: &str) -> StoreResult<bool> {
        let managed: Option<i64> = sqlx::query_scalar("SELECT managed FROM sessions WHERE id=?")
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(managed.unwrap_or(0) != 0)
    }

    // -- writes ------------------------------------------------------------

    pub async fn create_session(
        &self,
        data: &SessionCreate,
        owner: Option<&str>,
    ) -> StoreResult<SessionRead> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_stored();
        let encrypted = self.crypto.encrypt_password(&data.password).await?;
        let selected =
            serde_json::to_string(&data.selected_databases).unwrap_or_else(|_| "[]".into());
        sqlx::query(
            "INSERT INTO sessions (id, name, host, port, username, password_enc, default_db, query_limit, ssl_enabled, created_at, updated_at, selected_databases, owner_username, managed) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,0)",
        )
        .bind(&id)
        .bind(&data.name)
        .bind(&data.host)
        .bind(data.port)
        .bind(&data.username)
        .bind(encrypted)
        .bind(&data.default_db)
        .bind(data.query_limit)
        .bind(if data.ssl_enabled { 1 } else { 0 })
        .bind(&now)
        .bind(&now)
        .bind(selected)
        .bind(owner)
        .execute(&self.pool)
        .await?;
        #[cfg(feature = "test-faults")]
        if std::env::var_os("LAGUN_TEST_SESSION_VANISHES").is_some() {
            let _ = sqlx::query("DELETE FROM sessions WHERE id = ?")
                .bind(&id)
                .execute(&self.pool)
                .await;
        }
        self.get_session(&id, owner)
            .await?
            .map(Ok)
            .unwrap_or_else(|| {
                Err(StoreError::Other(
                    "session vanished after insert".to_string(),
                ))
            })
    }

    pub async fn update_session(
        &self,
        session_id: &str,
        data: &SessionUpdate,
        acting: Option<&str>,
        password: Option<&str>,
    ) -> StoreResult<Option<SessionRead>> {
        let mut assignments: Vec<(&str, SqliteValue)> = Vec::new();
        if let Some(name) = &data.name {
            assignments.push(("name", SqliteValue::Text(name.clone())));
        }
        if let Some(host) = &data.host {
            assignments.push(("host", SqliteValue::Text(host.clone())));
        }
        if let Some(port) = data.port {
            assignments.push(("port", SqliteValue::Integer(port)));
        }
        if let Some(username) = &data.username {
            assignments.push(("username", SqliteValue::Text(username.clone())));
        }
        if let Some(password) = password {
            let encrypted = self.crypto.encrypt_password(password).await?;
            assignments.push(("password_enc", SqliteValue::Text(encrypted)));
        }
        if let Some(default_db) = &data.default_db {
            assignments.push(("default_db", SqliteValue::Text(default_db.clone())));
        }
        if let Some(query_limit) = data.query_limit {
            assignments.push(("query_limit", SqliteValue::Integer(query_limit)));
        }
        if let Some(ssl_enabled) = data.ssl_enabled {
            assignments.push((
                "ssl_enabled",
                SqliteValue::Integer(if ssl_enabled { 1 } else { 0 }),
            ));
        }

        let mut per_user = false;
        if let Some(selected) = &data.selected_databases {
            if let Some(username) = acting {
                let managed: Option<i64> =
                    sqlx::query_scalar("SELECT managed FROM sessions WHERE id = ?")
                        .bind(session_id)
                        .fetch_optional(&self.pool)
                        .await?;
                if managed.unwrap_or(0) != 0 {
                    per_user = true;
                }
                if !per_user {
                    assignments.push((
                        "selected_databases",
                        SqliteValue::Text(
                            serde_json::to_string(selected).unwrap_or_else(|_| "[]".into()),
                        ),
                    ));
                }
                if per_user {
                    sqlx::query(
                        "INSERT INTO session_user_scope (session_id, username, selected_databases) VALUES (?, ?, ?) \
                         ON CONFLICT(session_id, username) DO UPDATE SET selected_databases = excluded.selected_databases",
                    )
                    .bind(session_id)
                    .bind(username)
                    .bind(serde_json::to_string(selected).unwrap_or_else(|_| "[]".into()))
                    .execute(&self.pool)
                    .await?;
                }
            } else {
                assignments.push((
                    "selected_databases",
                    SqliteValue::Text(
                        serde_json::to_string(selected).unwrap_or_else(|_| "[]".into()),
                    ),
                ));
            }
        }

        if assignments.is_empty() {
            return self.get_session(session_id, acting).await;
        }
        assignments.push(("updated_at", SqliteValue::Text(now_stored())));
        let set_clause = assignments
            .iter()
            .map(|(column, _)| format!("{column} = ?"))
            .collect::<Vec<_>>()
            .join(", ");
        let statement = format!("UPDATE sessions SET {set_clause} WHERE id = ?");
        let mut query = sqlx::query(&statement);
        for (_, value) in &assignments {
            query = match value {
                SqliteValue::Text(text) => query.bind(text.clone()),
                SqliteValue::Integer(number) => query.bind(*number),
            };
        }
        query.bind(session_id).execute(&self.pool).await?;
        #[cfg(feature = "test-faults")]
        if std::env::var_os("LAGUN_TEST_SESSION_VANISHES_ON_UPDATE").is_some() {
            let _ = sqlx::query("DELETE FROM sessions WHERE id = ?")
                .bind(session_id)
                .execute(&self.pool)
                .await;
        }
        self.get_session(session_id, acting).await
    }

    pub async fn delete_session(&self, session_id: &str) -> StoreResult<bool> {
        let result = sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM session_user_scope WHERE session_id = ?")
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn hide_shared_session(&self, session_id: &str, username: &str) -> StoreResult<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO hidden_shared_sessions (session_id, username) VALUES (?, ?)",
        )
        .bind(session_id)
        .bind(username)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_sessions_raw(&self) -> StoreResult<Vec<RawSession>> {
        let rows = sqlx::query(
            "SELECT id, name, host, port, username, password_enc, default_db, query_limit, \
             ssl_enabled, created_at, updated_at, selected_databases FROM sessions ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| RawSession {
                id: row.get("id"),
                name: row.get("name"),
                host: row.get("host"),
                port: row.get::<i64, _>("port") as u16,
                username: row.get("username"),
                password_enc: row.get("password_enc"),
                default_db: row.get("default_db"),
                query_limit: row.get::<i64, _>("query_limit") as u64,
                ssl_enabled: row.get::<i64, _>("ssl_enabled") != 0,
                selected_databases: parse_databases(
                    row.get::<Option<String>, _>("selected_databases"),
                ),
            })
            .collect())
    }

    // -- admin -------------------------------------------------------------

    pub async fn list_admin_connections(
        &self,
        after: Option<&str>,
        limit: i64,
    ) -> StoreResult<(Vec<AdminConnection>, Option<String>)> {
        let mut query = String::from(
            "SELECT s.id, s.name, s.host, s.port, s.username, s.default_db, s.query_limit, \
             s.ssl_enabled, s.created_at, s.updated_at, s.selected_databases, \
             s.managed_selected_databases, s.managed, s.is_default, s.owner_username, \
             s.config_key, (SELECT COUNT(*) FROM shared_session_access a WHERE a.session_id=s.id) AS shared_user_count \
             FROM sessions s",
        );
        let mut values: Vec<SqliteValue> = Vec::new();
        if let Some(cursor) = after {
            let decoded = AdminConnectionCursor::decode(cursor)?;
            query.push_str(
                " WHERE (s.managed < ? OR (s.managed = ? AND s.is_default < ?) OR \
                 (s.managed = ? AND s.is_default = ? AND s.name > ?) OR \
                 (s.managed = ? AND s.is_default = ? AND s.name = ? AND s.id > ?))",
            );
            let managed = SqliteValue::Integer(decoded.managed as i64);
            let default = SqliteValue::Integer(decoded.is_default as i64);
            let name = SqliteValue::Text(decoded.name.clone());
            values = vec![
                managed.clone(),
                managed.clone(),
                default.clone(),
                managed.clone(),
                default.clone(),
                name.clone(),
                managed,
                default,
                name,
                SqliteValue::Text(decoded.id.clone()),
            ];
        }
        query.push_str(" ORDER BY s.managed DESC, s.is_default DESC, s.name ASC, s.id ASC LIMIT ?");
        let mut bound = sqlx::query(&query);
        for value in &values {
            bound = match value {
                SqliteValue::Text(text) => bound.bind(text.clone()),
                SqliteValue::Integer(number) => bound.bind(*number),
            };
        }
        bound = bound.bind(limit);
        let rows = bound.fetch_all(&self.pool).await?;
        let items: Vec<AdminConnection> = rows
            .iter()
            .map(|row| AdminConnection {
                id: row.get("id"),
                name: row.get("name"),
                host: row.get("host"),
                port: row.get::<i64, _>("port") as u16,
                username: row.get("username"),
                default_db: row.get("default_db"),
                query_limit: row.get::<i64, _>("query_limit") as u64,
                ssl_enabled: row.get::<i64, _>("ssl_enabled") != 0,
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
                selected_databases: parse_databases(
                    row.get::<Option<String>, _>("selected_databases"),
                ),
                managed_selected_databases: parse_databases(
                    row.get::<Option<String>, _>("managed_selected_databases"),
                ),
                managed: row.get::<i64, _>("managed") != 0,
                is_default: row.get::<i64, _>("is_default") != 0,
                owner_username: row.get("owner_username"),
                config_key: row.get("config_key"),
                shared_user_count: row.get("shared_user_count"),
            })
            .collect();
        let next_cursor = if !items.is_empty() && items.len() as i64 == limit {
            let last = items.last().expect("checked non-empty");
            Some(
                AdminConnectionCursor {
                    managed: last.managed,
                    is_default: last.is_default,
                    name: last.name.clone(),
                    id: last.id.clone(),
                }
                .encode(),
            )
        } else {
            None
        };
        Ok((items, next_cursor))
    }

    pub async fn count_admin_connections(&self) -> StoreResult<(i64, i64, i64)> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS total, \
             COALESCE(SUM(CASE WHEN managed = 1 THEN 1 ELSE 0 END), 0) AS managed, \
             COALESCE(SUM(CASE WHEN managed = 1 THEN 0 ELSE 1 END), 0) AS private \
             FROM sessions",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok((row.get("total"), row.get("managed"), row.get("private")))
    }

    pub async fn audit_summary(&self, since: Option<&str>) -> StoreResult<(i64, i64)> {
        let row = if let Some(since) = since {
            sqlx::query(
                "SELECT COUNT(*) AS total, COUNT(DISTINCT username) AS users \
                 FROM audit_events WHERE occurred_at >= ?",
            )
            .bind(since)
            .fetch_one(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT COUNT(*) AS total, COUNT(DISTINCT username) AS users FROM audit_events",
            )
            .fetch_one(&self.pool)
            .await?
        };
        Ok((row.get("total"), row.get("users")))
    }

    pub async fn count_audit_before(&self, cutoff: &str) -> StoreResult<i64> {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE occurred_at < ?")
                .bind(cutoff)
                .fetch_one(&self.pool)
                .await?;
        Ok(count)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_audit(
        &self,
        username: &str,
        method: &str,
        path: &str,
        session_id: Option<&str>,
        details: Option<&str>,
        status_code: i64,
        duration_ms: f64,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO audit_events (occurred_at, username, method, path, session_id, details, status_code, duration_ms) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(now_stored())
        .bind(username)
        .bind(method)
        .bind(path)
        .bind(session_id)
        .bind(details)
        .bind(status_code)
        .bind(duration_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn list_audit(
        &self,
        username: Option<&str>,
        since: Option<&str>,
        limit: i64,
        path: Option<&str>,
        status_code: Option<i64>,
        search: Option<&str>,
        before_id: Option<i64>,
    ) -> StoreResult<Vec<crate::models::AuditEvent>> {
        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<SqliteValue> = Vec::new();
        if let Some(before_id) = before_id {
            clauses.push("id < ?".into());
            values.push(SqliteValue::Integer(before_id));
        }
        if let Some(username) = username {
            clauses.push("LOWER(username) LIKE LOWER(?) ESCAPE '\\'".into());
            values.push(SqliteValue::Text(contains_pattern(username)));
        }
        if let Some(since) = since {
            clauses.push("occurred_at >= ?".into());
            values.push(SqliteValue::Text(since.to_string()));
        }
        if let Some(path) = path {
            clauses.push("LOWER(path) LIKE LOWER(?) ESCAPE '\\'".into());
            values.push(SqliteValue::Text(contains_pattern(path)));
        }
        if let Some(status_code) = status_code {
            clauses.push("status_code = ?".into());
            values.push(SqliteValue::Integer(status_code));
        }
        if let Some(search) = search {
            let pattern = contains_pattern(search);
            clauses.push(
                "(LOWER(username) LIKE LOWER(?) ESCAPE '\\' OR LOWER(method) LIKE LOWER(?) ESCAPE '\\' OR \
                 LOWER(path) LIKE LOWER(?) ESCAPE '\\' OR LOWER(COALESCE(details, '')) LIKE LOWER(?) ESCAPE '\\')"
                    .into(),
            );
            for _ in 0..4 {
                values.push(SqliteValue::Text(pattern.clone()));
            }
        }
        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let query = format!(
            "SELECT id, occurred_at, username, method, path, session_id, details, status_code, duration_ms \
             FROM audit_events{where_clause} ORDER BY id DESC LIMIT ?"
        );
        let mut bound = sqlx::query(&query);
        for value in &values {
            bound = match value {
                SqliteValue::Text(text) => bound.bind(text.clone()),
                SqliteValue::Integer(number) => bound.bind(*number),
            };
        }
        let rows = bound.bind(limit).fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|row| crate::models::AuditEvent {
                id: row.get("id"),
                occurred_at: row.get("occurred_at"),
                username: row.get("username"),
                method: row.get("method"),
                path: row.get("path"),
                session_id: row.get("session_id"),
                details: row.get("details"),
                status_code: row.get("status_code"),
                duration_ms: row.get("duration_ms"),
            })
            .collect())
    }

    pub async fn purge_audit(&self, cutoff: &str) -> StoreResult<i64> {
        let removed = sqlx::query("DELETE FROM audit_events WHERE occurred_at < ?")
            .bind(cutoff)
            .execute(&self.pool)
            .await?
            .rows_affected() as i64;
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
            .fetch_one(&self.pool)
            .await?;
        if removed > 0 && (removed as f64) >= 0.25 * (removed + remaining) as f64 {
            sqlx::query("VACUUM").execute(&self.pool).await?;
        }
        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await;
        Ok(removed)
    }

    // -- settings ----------------------------------------------------------

    // -- managed connection sync ------------------------------------------

    pub async fn upsert_managed_session(&self, profile: &ManagedProfile) -> StoreResult<()> {
        let existing: Option<(String, String)> =
            sqlx::query_as("SELECT id, selected_databases FROM sessions WHERE config_key=?")
                .bind(&profile.key)
                .fetch_optional(&self.pool)
                .await?;
        let ceiling =
            serde_json::to_string(&profile.selected_databases).unwrap_or_else(|_| "[]".into());
        let session_id = if let Some((id, chosen_raw)) = existing {
            let chosen = parse_databases(Some(chosen_raw));
            let narrowed: Vec<String> = if profile.selected_databases.is_empty() {
                chosen
            } else {
                chosen
                    .into_iter()
                    .filter(|db| profile.selected_databases.contains(db))
                    .collect()
            };
            sqlx::query(
                "UPDATE sessions SET name=?, host=?, port=?, username=?, password_enc=?, \
                 default_db=?, query_limit=?, ssl_enabled=?, is_default=?, \
                 selected_databases=?, managed_selected_databases=?, managed=1 WHERE id=?",
            )
            .bind(&profile.name)
            .bind(&profile.host)
            .bind(profile.port)
            .bind(&profile.username)
            .bind(&profile.password_enc)
            .bind(&profile.default_db)
            .bind(profile.query_limit)
            .bind(if profile.ssl_enabled { 1 } else { 0 })
            .bind(if profile.is_default { 1 } else { 0 })
            .bind(serde_json::to_string(&narrowed).unwrap_or_else(|_| "[]".into()))
            .bind(ceiling)
            .bind(&id)
            .execute(&self.pool)
            .await?;
            id
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            let now = now_stored();
            sqlx::query(
                "INSERT INTO sessions (id,name,host,port,username,password_enc,default_db,\
                 query_limit,ssl_enabled,is_default,created_at,updated_at,selected_databases,\
                 managed_selected_databases,managed,config_key) \
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,1,?)",
            )
            .bind(&id)
            .bind(&profile.name)
            .bind(&profile.host)
            .bind(profile.port)
            .bind(&profile.username)
            .bind(&profile.password_enc)
            .bind(&profile.default_db)
            .bind(profile.query_limit)
            .bind(if profile.ssl_enabled { 1 } else { 0 })
            .bind(if profile.is_default { 1 } else { 0 })
            .bind(&now)
            .bind(&now)
            .bind("[]")
            .bind(ceiling)
            .bind(&profile.key)
            .execute(&self.pool)
            .await?;
            id
        };
        sqlx::query("DELETE FROM shared_session_access WHERE session_id=?")
            .bind(&session_id)
            .execute(&self.pool)
            .await?;
        for username in &profile.allowed_users {
            sqlx::query("INSERT INTO shared_session_access (session_id, username) VALUES (?, ?)")
                .bind(&session_id)
                .bind(username)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }
}

fn contains_pattern(value: &str) -> String {
    format!(
        "%{}%",
        value
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

#[derive(Debug, Clone)]
pub enum SqliteValue {
    Text(String),
    Integer(i64),
}

#[derive(Debug)]
pub struct RawSession {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password_enc: String,
    pub default_db: Option<String>,
    pub query_limit: u64,
    pub ssl_enabled: bool,
    pub selected_databases: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    #[error("invalid connection cursor")]
    BadCursor,
    #[error("{0}")]
    Other(String),
}

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Debug, Clone)]
pub struct AdminConnectionCursor {
    pub managed: bool,
    pub is_default: bool,
    pub name: String,
    pub id: String,
}

impl AdminConnectionCursor {
    pub fn encode(&self) -> String {
        use base64::Engine;
        let payload = json!([self.managed, self.is_default, self.name, self.id]);
        base64::engine::general_purpose::URL_SAFE.encode(payload.to_string())
    }

    pub fn decode(cursor: &str) -> StoreResult<Self> {
        use base64::Engine;
        let raw = base64::engine::general_purpose::URL_SAFE
            .decode(cursor)
            .map_err(|_| StoreError::BadCursor)?;
        let value: serde_json::Value =
            serde_json::from_slice(&raw).map_err(|_| StoreError::BadCursor)?;
        let array = value.as_array().ok_or(StoreError::BadCursor)?;
        if array.len() != 4 {
            return Err(StoreError::BadCursor);
        }
        let managed = array[0].as_bool().ok_or(StoreError::BadCursor)?;
        let is_default = array[1].as_bool().ok_or(StoreError::BadCursor)?;
        let name = array[2].as_str().ok_or(StoreError::BadCursor)?;
        let id = array[3].as_str().ok_or(StoreError::BadCursor)?;
        Ok(Self {
            managed,
            is_default,
            name: name.to_string(),
            id: id.to_string(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ManagedProfile {
    pub key: String,
    pub name: String,
    pub host: String,
    pub port: i64,
    pub username: String,
    pub password_enc: String,
    pub default_db: Option<String>,
    pub query_limit: i64,
    pub ssl_enabled: bool,
    pub is_default: bool,
    pub selected_databases: Vec<String>,
    pub allowed_users: Vec<String>,
}

/// Minimal YAML profile loader shared by startup and tests.
pub fn read_connections_file(path: &Path) -> Result<Vec<serde_yaml::Value>, String> {
    let raw =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let payload: serde_yaml::Value =
        serde_yaml::from_str(&raw).map_err(|error| format!("invalid YAML: {error}"))?;
    let entries = payload
        .get("connections")
        .and_then(|value| value.as_sequence())
        .ok_or_else(|| "connections.yaml: 'connections' must be a list".to_string())?;
    Ok(entries.clone())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::CryptoConfig;

    fn crypto_for(directory: &Path) -> Crypto {
        Crypto::new(CryptoConfig {
            keyring_service: "lagun-store-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: directory.join("master.key"),
            disable_keyring: true,
        })
    }

    async fn test_store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().expect("temp dir");
        let store = Store::open(
            &directory.path().join("lagun.db"),
            crypto_for(directory.path()),
            Duration::from_millis(10),
            2,
        )
        .await
        .expect("open store");
        (directory, store)
    }

    fn session(name: &str) -> SessionCreate {
        SessionCreate {
            name: name.into(),
            host: "127.0.0.1".into(),
            port: 3307,
            username: "dev".into(),
            password: "secret".into(),
            default_db: Some("dev".into()),
            query_limit: 100,
            ssl_enabled: false,
            selected_databases: vec!["dev".into()],
        }
    }

    fn managed_profile(key: &str, allowed: &[&str]) -> ManagedProfile {
        ManagedProfile {
            key: key.into(),
            name: format!("Managed {key}"),
            host: "127.0.0.1".into(),
            port: 3307,
            username: "shared".into(),
            password_enc: "encrypted".into(),
            default_db: Some("dev".into()),
            query_limit: 250,
            ssl_enabled: true,
            is_default: true,
            selected_databases: vec!["dev".into(), "other".into()],
            allowed_users: allowed.iter().map(|user| user.to_string()).collect(),
        }
    }

    #[tokio::test]
    async fn sessions_are_created_updated_listed_and_deleted() {
        let (_directory, store) = test_store().await;
        assert!(store.get_session("missing", None).await.unwrap().is_none());
        assert!(
            store
                .get_session_password("missing")
                .await
                .unwrap()
                .is_none()
        );
        assert!(!store.can_access_session("missing", "alice").await.unwrap());
        assert!(!store.is_managed_session("missing").await.unwrap());

        let first = store
            .create_session(&session("first"), Some("alice"))
            .await
            .unwrap();
        let second = store
            .create_session(&session("second"), Some("bob"))
            .await
            .unwrap();
        assert_eq!(first.port, 3307);
        assert_eq!(first.selected_databases, ["dev"]);
        assert_eq!(first.query_limit, 100);
        assert!(!first.managed);
        assert_eq!(
            store
                .get_session_password(&first.id)
                .await
                .unwrap()
                .unwrap(),
            "secret"
        );

        // Acting user on a private session is a no-op for scope.
        let update = SessionUpdate {
            name: Some("renamed".into()),
            host: Some("db.example.test".into()),
            port: Some(3308),
            username: Some("other".into()),
            default_db: Some("other_db".into()),
            query_limit: Some(250),
            ssl_enabled: Some(true),
            selected_databases: Some(vec!["one".into(), "two".into()]),
            ..Default::default()
        };
        let updated = store
            .update_session(&first.id, &update, Some("alice"), Some("new-secret"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "renamed");
        assert_eq!(updated.host, "db.example.test");
        assert_eq!(updated.port, 3308);
        assert_eq!(updated.username, "other");
        assert_eq!(updated.default_db.as_deref(), Some("other_db"));
        assert_eq!(updated.query_limit, 250);
        assert!(updated.ssl_enabled);
        assert_eq!(updated.selected_databases, ["one", "two"]);
        assert_eq!(
            store
                .get_session_password(&first.id)
                .await
                .unwrap()
                .unwrap(),
            "new-secret"
        );

        // An empty update only reads the session back.
        let unchanged = store
            .update_session(&first.id, &SessionUpdate::default(), None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.name, "renamed");
        assert!(
            store
                .update_session("missing", &update, None, None)
                .await
                .unwrap()
                .is_none()
        );

        assert!(store.get_session_raw(&first.id).await.unwrap().is_some());
        assert!(store.get_session_raw("missing").await.unwrap().is_none());
        let raw = store.list_sessions_raw().await.unwrap();
        assert_eq!(raw.len(), 2);
        assert_eq!(raw[0].name, "renamed");
        assert!(!raw[0].password_enc.is_empty());
        let all = store.list_sessions().await.unwrap();
        assert_eq!(all.len(), 2);

        assert!(store.can_access_session(&first.id, "alice").await.unwrap());
        assert!(
            !store
                .can_access_session(&first.id, "stranger")
                .await
                .unwrap()
        );
        assert!(store.delete_session(&first.id).await.unwrap());
        assert!(!store.delete_session(&first.id).await.unwrap());
        assert_eq!(store.list_sessions().await.unwrap().len(), 1);
        assert_eq!(second.name, "second");
    }

    #[tokio::test]
    async fn managed_sessions_apply_per_user_scope_and_inventory() {
        let (_directory, store) = test_store().await;
        let private = store
            .create_session(&session("private"), Some("alice"))
            .await
            .unwrap();
        // No managed sessions: the bulk scope query returns early.
        assert_eq!(
            store.list_sessions_for_user("alice").await.unwrap().len(),
            1
        );

        store
            .upsert_managed_session(&managed_profile("shared", &["alice", "bob"]))
            .await
            .unwrap();
        let sessions = store.list_sessions_for_user("alice").await.unwrap();
        assert_eq!(sessions.len(), 2);
        let managed = sessions
            .iter()
            .find(|session| session.managed)
            .expect("managed session");
        assert_eq!(managed.name, "Managed shared");
        assert_eq!(managed.managed_selected_databases, ["dev", "other"]);
        assert!(managed.selected_databases.is_empty());
        assert!(managed.is_default);
        assert!(managed.ssl_enabled);
        sqlx::query(
            "INSERT OR REPLACE INTO session_user_scope \
             (session_id, username, selected_databases) VALUES (?, ?, ?)",
        )
        .bind(&managed.id)
        .bind("alice")
        .bind("[\"dev\"]")
        .execute(&store.pool)
        .await
        .unwrap();
        let scoped = store.list_sessions_for_user("alice").await.unwrap();
        let scoped_managed = scoped
            .iter()
            .find(|session| session.managed)
            .expect("scoped managed session");
        assert_eq!(scoped_managed.selected_databases, ["dev"]);
        assert!(store.is_managed_session(&managed.id).await.unwrap());
        assert!(
            store
                .can_access_session(&managed.id, "alice")
                .await
                .unwrap()
        );
        assert!(
            !store
                .can_access_session(&managed.id, "carol")
                .await
                .unwrap()
        );
        assert!(
            store
                .list_sessions_for_user("carol")
                .await
                .unwrap()
                .is_empty()
        );

        let scope = SessionUpdate {
            selected_databases: Some(vec!["dev".into()]),
            ..Default::default()
        };
        let scoped = store
            .update_session(&managed.id, &scope, Some("alice"), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(scoped.selected_databases, ["dev"]);
        // The stored ceiling is untouched by a per-user scope update.
        assert_eq!(scoped.managed_selected_databases, ["dev", "other"]);
        assert_eq!(
            store
                .get_session(&managed.id, Some("bob"))
                .await
                .unwrap()
                .unwrap()
                .selected_databases,
            Vec::<String>::new()
        );
        // A managed update without an acting user writes the columns directly.
        let raw_update = store
            .update_session(&managed.id, &scope, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(raw_update.selected_databases, ["dev"]);

        store
            .hide_shared_session(&managed.id, "alice")
            .await
            .unwrap();
        store
            .hide_shared_session(&managed.id, "alice")
            .await
            .unwrap();
        assert!(
            store
                .list_sessions_for_user("alice")
                .await
                .unwrap()
                .iter()
                .all(|session| !session.managed)
        );
        assert!(
            !store
                .can_access_session(&managed.id, "alice")
                .await
                .unwrap()
        );
        let bob = store.list_sessions_for_user("bob").await.unwrap();
        assert_eq!(bob.len(), 1);
        assert_eq!(bob[0].selected_databases, Vec::<String>::new());

        // Upserting the same key updates in place and narrows the stored scope.
        let mut profile = managed_profile("shared", &["bob"]);
        profile.selected_databases = vec!["dev".into()];
        store.upsert_managed_session(&profile).await.unwrap();
        let raw = store
            .list_sessions_raw()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == managed.id)
            .expect("managed raw row");
        assert_eq!(raw.selected_databases, ["dev"]);
        assert!(
            !store
                .can_access_session(&managed.id, "alice")
                .await
                .unwrap()
        );
        assert!(store.can_access_session(&managed.id, "bob").await.unwrap());

        let (total, managed_count, private_count) = store.count_admin_connections().await.unwrap();
        assert_eq!((total, managed_count, private_count), (2, 1, 1));

        let (first_page, cursor) = store.list_admin_connections(None, 1).await.unwrap();
        assert_eq!(first_page.len(), 1);
        assert_eq!(first_page[0].id, managed.id);
        assert_eq!(first_page[0].shared_user_count, 1);
        let cursor = cursor.expect("next cursor");
        let (second_page, next) = store
            .list_admin_connections(Some(&cursor), 1)
            .await
            .unwrap();
        assert_eq!(second_page.len(), 1);
        assert_eq!(second_page[0].id, private.id);
        let cursor = next.expect("second cursor");
        let (third_page, next) = store
            .list_admin_connections(Some(&cursor), 1)
            .await
            .unwrap();
        assert!(third_page.is_empty());
        assert!(next.is_none());
        assert!(store.list_admin_connections(Some("!!!"), 10).await.is_err());

        // Corrupt scope JSON falls back to an empty list.
        sqlx::query(
            "INSERT INTO session_user_scope (session_id, username, selected_databases) VALUES (?, ?, ?)",
        )
        .bind(&managed.id)
        .bind("dave")
        .bind("not-json")
        .execute(&store.pool)
        .await
        .unwrap();
        store
            .upsert_managed_session(&managed_profile("shared", &["dave"]))
            .await
            .unwrap();
        assert!(
            store
                .get_session(&managed.id, Some("dave"))
                .await
                .unwrap()
                .unwrap()
                .selected_databases
                .is_empty()
        );

        // Corrupt stored values clamp to safe defaults instead of failing reads.
        sqlx::query(
            "UPDATE sessions SET port = 70000, query_limit = 0, created_at = 'not-a-date', selected_databases = 'nope' WHERE id = ?",
        )
        .bind(&private.id)
        .execute(&store.pool)
        .await
        .unwrap();
        let corrupt = store.get_session(&private.id, None).await.unwrap().unwrap();
        assert_eq!(corrupt.port, u16::MAX);
        assert_eq!(corrupt.query_limit, 1);
        assert_eq!(corrupt.created_at, DateTime::<Utc>::UNIX_EPOCH);
        assert!(corrupt.selected_databases.is_empty());

        store.delete_session(&managed.id).await.unwrap();
        assert!(
            store
                .get_session(&managed.id, None)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn audit_events_are_filtered_purged_and_summarized() {
        let (_directory, store) = test_store().await;
        assert_eq!(store.audit_summary(None).await.unwrap(), (0, 0));
        assert_eq!(store.count_audit_before("9999").await.unwrap(), 0);

        for (user, method, path, session, details, status) in [
            ("alice", "GET", "/api/v1/sessions", None, None, 200),
            (
                "bob",
                "POST",
                "/api/v1/sessions/abc/query",
                Some("abc"),
                Some(r#"{"sql":"SELECT 1"}"#),
                500,
            ),
            (
                "Alice",
                "DELETE",
                "/api/v1/admin/users/carol",
                None,
                Some("removed"),
                200,
            ),
        ] {
            store
                .record_audit(user, method, path, session, details, status, 1.5)
                .await
                .unwrap();
        }

        let (total, users) = store.audit_summary(None).await.unwrap();
        assert_eq!((total, users), (3, 3));
        let (recent, recent_users) = store
            .audit_summary(Some("2000-01-01T00:00:00Z"))
            .await
            .unwrap();
        assert_eq!((recent, recent_users), (3, 3));
        let (future, future_users) = store
            .audit_summary(Some("2999-01-01T00:00:00Z"))
            .await
            .unwrap();
        assert_eq!((future, future_users), (0, 0));
        assert_eq!(
            store
                .count_audit_before("2999-01-01T00:00:00Z")
                .await
                .unwrap(),
            3
        );

        assert_eq!(
            store
                .list_audit(None, None, 10, None, None, None, None)
                .await
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            store
                .list_audit(Some("ali"), None, 10, None, None, None, None)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            store
                .list_audit(None, Some("2000-01-01"), 10, None, None, None, None)
                .await
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            store
                .list_audit(None, None, 10, Some("query"), None, None, None)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .list_audit(None, None, 10, None, Some(500), None, None)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .list_audit(None, None, 10, None, None, Some("removed"), None)
                .await
                .unwrap()
                .len(),
            1
        );
        let before_id = store
            .list_audit(None, None, 2, None, None, None, None)
            .await
            .unwrap()[1]
            .id;
        assert_eq!(
            store
                .list_audit(None, None, 10, None, None, None, Some(before_id))
                .await
                .unwrap()
                .len(),
            1
        );
        let all = store
            .list_audit(
                Some("ali"),
                Some("2000"),
                10,
                Some("sessions"),
                Some(200),
                Some("get"),
                Some(100),
            )
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].username, "alice");

        // An event with LIKE metacharacters still matches literally.
        store
            .record_audit("percent%user", "GET", "/a_b/c", None, None, 200, 0.2)
            .await
            .unwrap();
        assert_eq!(
            store
                .list_audit(Some("percent%"), None, 10, Some("a_b"), None, None, None)
                .await
                .unwrap()
                .len(),
            1
        );

        // Nothing old enough: no vacuum branch.
        assert_eq!(store.purge_audit("1970-01-01T00:00:01Z").await.unwrap(), 0);
        assert_eq!(
            store
                .list_audit(None, None, 10, None, None, None, None)
                .await
                .unwrap()
                .len(),
            4
        );
        // Remove everything; this crosses the 25% threshold and vacuums.
        assert_eq!(store.purge_audit("2999-01-01T00:00:00Z").await.unwrap(), 4);
        assert_eq!(
            store
                .list_audit(None, None, 10, None, None, None, None)
                .await
                .unwrap()
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn purge_below_the_vacuum_threshold_keeps_the_file() {
        let (_directory, store) = test_store().await;
        for index in 0..5 {
            store
                .record_audit(
                    &format!("user{index}"),
                    "GET",
                    "/api/v1/test",
                    None,
                    None,
                    200,
                    1.0,
                )
                .await
                .unwrap();
        }
        sqlx::query("UPDATE audit_events SET occurred_at = '1970-01-01T00:00:00Z' WHERE id = 1")
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(store.purge_audit("1980-01-01T00:00:00Z").await.unwrap(), 1);
        assert_eq!(
            store
                .list_audit(None, None, 10, None, None, None, None)
                .await
                .unwrap()
                .len(),
            4
        );
    }

    #[tokio::test]
    async fn opening_the_filesystem_root_reports_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let result = Store::open(
            Path::new("/"),
            crypto_for(directory.path()),
            Duration::from_millis(10),
            1,
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn invalid_ciphertext_and_unwritable_paths_report_errors() {
        let (_directory, store) = test_store().await;
        let created = store
            .create_session(&session("broken"), None)
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET password_enc = 'not-a-token' WHERE id = ?")
            .bind(&created.id)
            .execute(&store.pool)
            .await
            .unwrap();
        assert!(store.get_session_password(&created.id).await.is_err());

        let directory = tempfile::tempdir().unwrap();
        let broken_key = directory.path().join("broken-key");
        std::fs::create_dir(&broken_key).unwrap();
        let broken_crypto = Crypto::new(CryptoConfig {
            keyring_service: "lagun-store-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: broken_key,
            disable_keyring: true,
        });
        let broken = Store::open(
            &directory.path().join("broken.db"),
            broken_crypto,
            Duration::from_millis(10),
            1,
        )
        .await
        .expect("open with broken key");
        assert!(
            broken
                .create_session(&session("broken-key"), None)
                .await
                .is_err()
        );

        let directory = tempfile::tempdir().unwrap();
        let not_a_directory = directory.path().join("file");
        std::fs::write(&not_a_directory, "x").unwrap();
        let error = Store::open(
            &not_a_directory.join("nested").join("lagun.db"),
            crypto_for(directory.path()),
            Duration::from_millis(10),
            0,
        )
        .await;
        assert!(error.is_err());
    }

    #[tokio::test]
    async fn version_one_databases_gain_the_scope_table() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("old.db");
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, host TEXT NOT NULL, port INTEGER NOT NULL,
                username TEXT NOT NULL, password_enc TEXT NOT NULL, default_db TEXT,
                query_limit INTEGER NOT NULL, ssl_enabled INTEGER NOT NULL, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL, selected_databases TEXT NOT NULL,
                owner_username TEXT, managed INTEGER NOT NULL, config_key TEXT, is_default INTEGER NOT NULL,
                managed_selected_databases TEXT NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("PRAGMA user_version = 1")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let store = Store::open(
            &path,
            crypto_for(directory.path()),
            Duration::from_millis(10),
            1,
        )
        .await
        .expect("migrate v1 to v2");
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let scope_table: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'session_user_scope'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(scope_table, 1);
        // Opening a current database is a no-op migration.
        store.close().await;
        let reopened = Store::open(
            &path,
            crypto_for(directory.path()),
            Duration::from_millis(10),
            1,
        )
        .await
        .expect("open current");
        assert!(reopened.list_sessions().await.unwrap().is_empty());
    }

    #[test]
    fn stored_timestamps_use_seconds_when_microseconds_are_zero() {
        // The second-precision branch only occurs when the clock lands exactly
        // on a microsecond boundary. Sampling many timestamps exercises it
        // without changing how timestamps are stored.
        let mut saw_second_precision = false;
        for _ in 0..20_000_000 {
            let value = now_stored();
            assert!(value.contains('T'));
            if !value.contains('.') {
                saw_second_precision = true;
                break;
            }
        }
        assert!(saw_second_precision);
    }

    #[test]
    fn cursor_and_connection_file_helpers_validate_input() {
        let cursor = AdminConnectionCursor {
            managed: true,
            is_default: false,
            name: "name".into(),
            id: "id".into(),
        };
        let encoded = cursor.encode();
        let decoded = AdminConnectionCursor::decode(&encoded).unwrap();
        assert!(decoded.managed);
        assert!(!decoded.is_default);
        assert_eq!(decoded.name, "name");
        assert_eq!(decoded.id, "id");

        for invalid in ["", "!!!", "bm90LWpzb24", "e30", "WzEsMiwzXQ"] {
            assert!(AdminConnectionCursor::decode(invalid).is_err(), "{invalid}");
        }
        let wrong_types = {
            use base64::Engine;
            base64::engine::general_purpose::URL_SAFE.encode("[1,false,\"n\",\"i\"]")
        };
        assert!(AdminConnectionCursor::decode(&wrong_types).is_err());
        let wrong_length = {
            use base64::Engine;
            base64::engine::general_purpose::URL_SAFE.encode("[true,false,\"n\",\"i\",1]")
        };
        assert!(AdminConnectionCursor::decode(&wrong_length).is_err());

        let pattern = contains_pattern(r#"a%b_c\d"#);
        assert_eq!(pattern, r#"%a\%b\_c\\d%"#);
        assert_eq!(parse_databases(None), Vec::<String>::new());
        assert_eq!(parse_databases(Some(String::new())), Vec::<String>::new());
        assert_eq!(
            parse_databases(Some("[\"a\",\"b\"]".into())),
            vec!["a".to_string(), "b".to_string()]
        );
        assert!(parse_databases(Some("bad".into())).is_empty());
        assert!(parse_stored("2024-01-01T00:00:00Z") > DateTime::<Utc>::UNIX_EPOCH);
        assert_eq!(parse_stored("bad"), DateTime::<Utc>::UNIX_EPOCH);

        let directory = tempfile::tempdir().unwrap();
        let valid = directory.path().join("connections.yaml");
        std::fs::write(
            &valid,
            "connections:\n  - id: one\n    name: One\n  - id: two\n",
        )
        .unwrap();
        assert_eq!(read_connections_file(&valid).unwrap().len(), 2);
        let top_level = directory.path().join("top.yaml");
        std::fs::write(&top_level, "- a\n- b\n").unwrap();
        assert!(read_connections_file(&top_level).is_err());
        let malformed = directory.path().join("bad.yaml");
        std::fs::write(&malformed, "connections: [").unwrap();
        assert!(read_connections_file(&malformed).is_err());
        assert!(read_connections_file(&directory.path().join("missing.yaml")).is_err());
    }
}
