//! SQLite metadata store: saved connections, per-user scope, audit events.
//!
//! The schema and `PRAGMA user_version` migrations are byte-compatible with the
//! Python server, so an existing `~/.lagun/lagun.db` opens in place.

use std::path::Path;
use std::str::FromStr;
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
        .unwrap_or_else(|_| Utc::now())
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
    pub async fn open(path: &Path, crypto: Crypto, busy: Duration) -> StoreResult<Self> {
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                tracing::warn!(path = %parent.display(), error = %error, "could not create the store directory");
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
            .unwrap_or_else(|_| SqliteConnectOptions::new().filename(path))
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(busy.max(Duration::from_millis(1000)))
            .foreign_keys(false);
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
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
        if version < 2 {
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
        }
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
        self.get_session(&id, owner)
            .await?
            .ok_or(StoreError::BadCursor)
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

    pub async fn get_setting(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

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

    pub async fn shared_access_users(&self, session_id: &str) -> StoreResult<Vec<String>> {
        let rows = sqlx::query("SELECT username FROM shared_session_access WHERE session_id=?")
            .bind(session_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(|row| row.get("username")).collect())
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
