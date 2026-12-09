//! Wire models. Field names, optionality, and defaults mirror the Python
//! Pydantic models so the existing SPA needs no changes.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct SessionRead {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub default_db: Option<String>,
    pub query_limit: u64,
    pub ssl_enabled: bool,
    pub selected_databases: Vec<String>,
    pub managed_selected_databases: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub managed: bool,
    pub is_default: bool,
}

#[derive(Clone, Deserialize)]
pub struct SessionCreate {
    pub name: String,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: i64,
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub default_db: Option<String>,
    #[serde(default = "default_query_limit")]
    pub query_limit: i64,
    #[serde(default)]
    pub ssl_enabled: bool,
    #[serde(default)]
    pub selected_databases: Vec<String>,
}

#[derive(Clone, Default, Deserialize)]
pub struct SessionUpdate {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<i64>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub default_db: Option<String>,
    #[serde(default)]
    pub query_limit: Option<i64>,
    #[serde(default)]
    pub ssl_enabled: Option<bool>,
    #[serde(default)]
    pub selected_databases: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestResult {
    pub ok: bool,
    pub server_version: Option<String>,
    pub latency_ms: Option<f64>,
    pub databases: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct ProbeRequest {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: i64,
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub ssl_enabled: bool,
}

fn default_host() -> String {
    "localhost".to_string()
}
fn default_port() -> i64 {
    3306
}
fn default_query_limit() -> i64 {
    100
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
pub struct QueryRequest {
    pub sql: String,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub execution_id: Option<String>,
    #[serde(default)]
    pub tab_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct QueryTimings {
    pub pool_wait_ms: f64,
    pub setup_ms: f64,
    pub execute_ms: f64,
    pub fetch_ms: f64,
    pub value_serialize_ms: f64,
    pub total_ms: f64,
    pub metadata_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub row_count: usize,
    pub exec_time_ms: f64,
    pub error: Option<String>,
    pub affected_rows: Option<i64>,
    pub insert_id: Option<i64>,
    pub truncated: bool,
    pub execution_id: Option<String>,
    pub timings: Option<QueryTimings>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScriptQueryRequest {
    pub execution_id: String,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub sql: Option<String>,
    #[serde(default)]
    pub statements: Option<Vec<String>>,
    #[serde(default = "default_script_mode")]
    pub mode: String,
    #[serde(default)]
    pub tab_id: Option<String>,
}

fn default_script_mode() -> String {
    "transaction".to_string()
}

#[derive(Debug, Clone, Serialize)]
pub struct ScriptQueryError {
    pub code: String,
    pub problem: String,
    pub cause: String,
    pub fix: String,
    pub docs_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScriptQueryResult {
    pub ok: bool,
    pub execution_id: String,
    pub statements_executed: usize,
    pub affected_rows: i64,
    pub exec_time_ms: f64,
    pub failed_statement_index: Option<usize>,
    pub failed_statement_preview: Option<String>,
    pub rolled_back: bool,
    pub error: Option<ScriptQueryError>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SequentialScriptRequest {
    pub execution_id: String,
    pub sql: String,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub tab_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SequentialScriptResultSet {
    pub statement_index: usize,
    pub result_set_index: usize,
    pub sql: String,
    pub result: QueryResult,
}

#[derive(Debug, Clone, Serialize)]
pub struct SequentialScriptResult {
    pub ok: bool,
    pub execution_id: String,
    pub statement_count: usize,
    pub statements_executed: usize,
    pub exec_time_ms: f64,
    pub failed_statement_index: Option<usize>,
    pub error: Option<String>,
    pub result_sets: Vec<SequentialScriptResultSet>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScriptQueryValidationResult {
    pub ok: bool,
    pub statement_count: usize,
    pub operation_counts: std::collections::BTreeMap<String, usize>,
    pub rejected_statement_index: Option<usize>,
    pub rejected_statement_preview: Option<String>,
    pub error: Option<ScriptQueryError>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CellUpdateRequest {
    pub database: String,
    pub table: String,
    pub primary_key: serde_json::Map<String, Value>,
    pub column: String,
    pub new_value: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct CellUpdateResult {
    pub ok: bool,
    pub affected_rows: i64,
    pub sql_executed: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RowInsertRequest {
    pub database: String,
    pub table: String,
    pub values: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RowInsertResult {
    pub ok: bool,
    pub insert_id: Option<i64>,
    pub affected_rows: i64,
    pub sql_executed: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RowUpdateRequest {
    pub database: String,
    pub table: String,
    pub primary_key: serde_json::Map<String, Value>,
    pub updates: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RowUpdateResult {
    pub ok: bool,
    pub affected_rows: i64,
    pub sql_executed: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RowDeleteRequest {
    pub database: String,
    pub table: String,
    pub primary_keys: Vec<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RowDeleteResult {
    pub ok: bool,
    pub affected_rows: i64,
    pub sql_executed: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueryKillResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// Schema and DDL
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub column_type: String,
    pub is_nullable: bool,
    pub column_default: Option<String>,
    pub is_primary_key: bool,
    pub is_auto_increment: bool,
    pub extra: String,
    pub comment: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub is_unique: bool,
    pub index_type: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RowKeyInfo {
    pub columns: Vec<String>,
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableInfo {
    pub name: String,
    pub table_type: String,
    pub engine: Option<String>,
    pub row_count: Option<i64>,
    pub data_length: Option<i64>,
    pub comment: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    #[serde(rename = "type")]
    pub data_type: String,
    #[serde(default = "default_true")]
    pub nullable: bool,
    #[serde(default)]
    pub auto_increment: bool,
    #[serde(default)]
    pub primary_key: bool,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateTableRequest {
    pub name: String,
    pub columns: Vec<ColumnDef>,
    #[serde(default = "default_engine")]
    pub engine: String,
    #[serde(default = "default_charset")]
    pub charset: String,
    #[serde(default = "default_collation")]
    pub collation: String,
}

fn default_engine() -> String {
    "InnoDB".into()
}
fn default_charset() -> String {
    "utf8mb4".into()
}
fn default_collation() -> String {
    "utf8mb4_unicode_ci".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateIndexRequest {
    pub name: String,
    pub columns: Vec<String>,
    #[serde(default)]
    pub unique: bool,
    #[serde(default = "default_index_type")]
    pub index_type: String,
}

fn default_index_type() -> String {
    "BTREE".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetPrimaryKeyRequest {
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AddColumnRequest {
    pub name: String,
    #[serde(rename = "type")]
    pub data_type: String,
    #[serde(default = "default_true")]
    pub nullable: bool,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub default_is_literal: bool,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModifyColumnRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub data_type: String,
    #[serde(default)]
    pub nullable: Option<bool>,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub default_is_literal: bool,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableDdlResult {
    pub ok: bool,
    pub sql: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableOperationResult {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AnalyzeTableResult {
    pub ok: bool,
    pub analyzed: bool,
    pub row_count: Option<i64>,
    pub data_length: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateSqlResult {
    pub create_sql: String,
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ServerConfig {
    pub ldap_enabled: bool,
    pub ldap_idle_timeout: i64,
    pub is_admin: bool,
    pub query_max_result_rows: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExportRequest {
    pub passphrase: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionExport {
    pub version: i64,
    pub exported_at: String,
    pub kdf: String,
    pub kdf_salt: String,
    pub kdf_iterations: u32,
    pub sessions: Vec<ExportedSession>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportedSession {
    pub source_id: String,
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

#[derive(Debug, Clone, Deserialize)]
pub struct ImportConfig {
    pub database: String,
    #[serde(default = "default_import_format")]
    pub format: String,
    #[serde(default)]
    pub table: Option<String>,
    #[serde(default = "default_csv_delimiter")]
    pub delimiter: String,
    #[serde(default = "default_csv_quotechar")]
    pub quotechar: String,
    #[serde(default = "default_csv_quotechar")]
    pub escapechar: String,
    #[serde(default = "default_csv_lineterminator")]
    pub lineterminator: String,
    #[serde(default = "default_import_encoding")]
    pub encoding: String,
    #[serde(default = "default_true")]
    pub first_row_header: bool,
    #[serde(default = "default_import_strategy")]
    pub strategy: String,
    #[serde(default = "default_import_batch_size")]
    pub batch_size: i64,
    #[serde(default)]
    pub preserve_empty_strings: bool,
}

fn default_import_format() -> String {
    "csv".into()
}
fn default_import_encoding() -> String {
    "utf-8".into()
}
fn default_import_strategy() -> String {
    "insert".into()
}
fn default_import_batch_size() -> i64 {
    500
}
fn default_csv_delimiter() -> String {
    ",".into()
}
fn default_csv_quotechar() -> String {
    "\"".into()
}
fn default_csv_lineterminator() -> String {
    "\r\n".into()
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportResult {
    pub ok: bool,
    pub rows_processed: i64,
    pub rows_imported: i64,
    pub method: String,
    pub error: Option<String>,
    pub warnings: Vec<String>,
    pub statements_processed: i64,
    pub statements_succeeded: i64,
    pub error_statement: Option<String>,
    pub error_line: Option<i64>,
    pub partial: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total_lines_sampled: usize,
    pub format: String,
    pub statements: Vec<PreviewStatement>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewStatement {
    pub line: i64,
    pub sql: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigImportResult {
    pub imported: usize,
    pub skipped: usize,
}

// ---------------------------------------------------------------------------
// Admin and presence
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct AdminConnection {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub default_db: Option<String>,
    pub query_limit: u64,
    pub ssl_enabled: bool,
    pub created_at: String,
    pub updated_at: String,
    pub selected_databases: Vec<String>,
    pub managed_selected_databases: Vec<String>,
    pub managed: bool,
    pub is_default: bool,
    pub owner_username: Option<String>,
    pub config_key: Option<String>,
    pub shared_user_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminConnectionsResponse {
    pub items: Vec<AdminConnection>,
    pub next_cursor: Option<String>,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminOverview {
    pub connection_count: i64,
    pub managed_connection_count: i64,
    pub private_connection_count: i64,
    pub audit_event_count: i64,
    pub audit_user_count: i64,
    pub live_user_count: usize,
    pub active_query_count: usize,
    pub window_hours: i64,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminUser {
    pub username: String,
    pub active_clients: i64,
    pub active_tabs: i64,
    pub policy_state: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminUsersResponse {
    pub items: Vec<AdminUser>,
    pub fingerprint: String,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminUserAddResult {
    pub ok: bool,
    pub username: String,
    pub policy_state: String,
    pub restart_required: bool,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminUserRemovalResult {
    pub ok: bool,
    pub username: String,
    pub policy_state: String,
    pub restart_required: bool,
    pub revoked_sessions: i64,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: i64,
    pub occurred_at: String,
    pub username: String,
    pub method: String,
    pub path: String,
    pub session_id: Option<String>,
    pub details: Option<String>,
    pub status_code: i64,
    pub duration_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminActivityResponse {
    pub items: Vec<AuditEvent>,
    pub next_before_id: Option<i64>,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveQuery {
    pub session_id: String,
    pub execution_id: String,
    pub username: String,
    pub database: Option<String>,
    pub tab_id: Option<String>,
    pub sql: String,
    pub started_at: String,
    pub elapsed_ms: f64,
    pub state: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminQueriesResponse {
    pub items: Vec<ActiveQuery>,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminPresenceResponse {
    pub items: Vec<PresenceEntry>,
    pub stale_after_seconds: i64,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PresenceEntry {
    pub username: String,
    pub client_id: String,
    pub active_tab_id: Option<String>,
    pub tabs: Vec<serde_json::Map<String, Value>>,
    pub seen_at: String,
    pub age_seconds: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminRetention {
    pub older_than_days: i64,
    pub minimum_age_days: i64,
    pub eligible_count: i64,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminPurgeResult {
    pub deleted: i64,
    pub older_than_days: i64,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PresenceUpdate {
    pub client_id: String,
    #[serde(default)]
    pub active_tab_id: Option<String>,
    #[serde(default)]
    pub tabs: Vec<PresenceTab>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PresenceTab {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub label: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_search: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PresenceAck {
    pub ok: bool,
    pub seen_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PresenceRemovalResult {
    pub ok: bool,
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn session_and_probe_defaults_match_the_legacy_models() {
        let session: SessionCreate = serde_json::from_value(serde_json::json!({
            "name": "test",
            "username": "dev"
        }))
        .unwrap();
        assert_eq!(session.host, "localhost");
        assert_eq!(session.port, 3306);
        assert_eq!(session.password, "");
        assert!(session.default_db.is_none());
        assert_eq!(session.query_limit, 100);
        assert!(!session.ssl_enabled);
        assert!(session.selected_databases.is_empty());

        let probe: ProbeRequest = serde_json::from_value(serde_json::json!({
            "username": "dev"
        }))
        .unwrap();
        assert_eq!(probe.host, "localhost");
        assert_eq!(probe.port, 3306);
        assert_eq!(probe.password, "");
        assert!(!probe.ssl_enabled);

        let script: ScriptQueryRequest = serde_json::from_value(serde_json::json!({
            "execution_id": "id"
        }))
        .unwrap();
        assert_eq!(script.mode, "transaction");
        assert!(script.sql.is_none());
        assert!(script.statements.is_none());
        assert!(script.database.is_none());
        assert!(script.tab_id.is_none());

        let sequential: SequentialScriptRequest = serde_json::from_value(serde_json::json!({
            "execution_id": "id",
            "sql": "SELECT 1"
        }))
        .unwrap();
        assert!(sequential.limit.is_none());
        assert!(sequential.database.is_none());
        assert!(sequential.tab_id.is_none());
    }

    #[test]
    fn ddl_defaults_are_applied_when_fields_are_missing() {
        let table: CreateTableRequest = serde_json::from_value(serde_json::json!({
            "name": "t",
            "columns": [{"name": "id", "type": "INT"}]
        }))
        .unwrap();
        assert_eq!(table.engine, "InnoDB");
        assert_eq!(table.charset, "utf8mb4");
        assert_eq!(table.collation, "utf8mb4_unicode_ci");
        assert!(table.columns[0].nullable);
        assert!(!table.columns[0].auto_increment);
        assert!(!table.columns[0].primary_key);
        assert!(table.columns[0].default.is_none());
        assert!(table.columns[0].comment.is_none());

        let index: CreateIndexRequest = serde_json::from_value(serde_json::json!({
            "name": "idx",
            "columns": ["id"]
        }))
        .unwrap();
        assert!(!index.unique);
        assert_eq!(index.index_type, "BTREE");

        let column: AddColumnRequest = serde_json::from_value(serde_json::json!({
            "name": "c",
            "type": "INT"
        }))
        .unwrap();
        assert!(column.nullable);
        assert!(!column.default_is_literal);
        assert!(column.default.is_none());
        assert!(column.comment.is_none());

        let modify: ModifyColumnRequest = serde_json::from_value(serde_json::json!({
            "type": "INT"
        }))
        .unwrap();
        assert!(modify.name.is_none());
        assert!(modify.nullable.is_none());
        assert!(!modify.default_is_literal);

        let presence: PresenceTab = serde_json::from_value(serde_json::json!({
            "id": "t", "type": "query", "label": "Query", "session_id": "s"
        }))
        .unwrap();
        assert!(presence.database.is_none());
        assert!(presence.row_limit.is_none());
        let value = serde_json::to_value(&presence).unwrap();
        assert!(value.get("database").is_none());
        assert!(value.get("table").is_none());
    }

    #[test]
    fn import_defaults_match_the_csv_wire_format() {
        let config: ImportConfig = serde_json::from_value(serde_json::json!({
            "database": "db"
        }))
        .unwrap();
        assert_eq!(config.format, "csv");
        assert_eq!(config.delimiter, ",");
        assert_eq!(config.quotechar, "\"");
        assert_eq!(config.escapechar, "\"");
        assert_eq!(config.lineterminator, "\r\n");
        assert_eq!(config.encoding, "utf-8");
        assert!(config.first_row_header);
        assert_eq!(config.strategy, "insert");
        assert_eq!(config.batch_size, 500);
        assert!(!config.preserve_empty_strings);
        assert!(config.table.is_none());
    }

    #[test]
    fn result_models_default_to_empty_values() {
        let result = QueryResult::default();
        assert!(result.columns.is_empty());
        assert!(result.rows.is_empty());
        assert_eq!(result.row_count, 0);
        assert!(!result.truncated);
        assert!(result.error.is_none());
        let timings = QueryTimings::default();
        assert_eq!(timings.total_ms, 0.0);
        assert!(timings.metadata_ms.is_none());
        let request = QueryRequest::default();
        assert_eq!(request.sql, "");
        assert!(request.limit.is_none());
        let update = SessionUpdate::default();
        assert!(update.name.is_none());
        assert!(update.selected_databases.is_none());
    }
}
