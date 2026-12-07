//! Cell and row writes from the data grid.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde_json::Value;

use crate::auth::Identity;
use crate::db::exec::{ExecFailure, run_query, run_statement};
use crate::db::pool::Lease;
use crate::db::row_key::{ROW_KEY_SQL, RowKey, select_row_key};
use crate::error::ApiError;
use crate::models::{
    CellUpdateRequest, CellUpdateResult, RowDeleteRequest, RowDeleteResult, RowInsertRequest,
    RowInsertResult, RowUpdateRequest, RowUpdateResult,
};
use crate::state::AppState;

use super::common::{open_session, quote_ident};

const BINARY_DATA_TYPES: [&str; 16] = [
    "binary",
    "varbinary",
    "blob",
    "tinyblob",
    "mediumblob",
    "longblob",
    "bit",
    "geometry",
    "point",
    "linestring",
    "polygon",
    "multipoint",
    "multilinestring",
    "multipolygon",
    "geometrycollection",
    "vector",
];
const ROW_DELETE_MAX_ECHO: usize = 50;

enum RowOpError {
    Timeout(String),
    Other(String),
}

impl RowOpError {
    fn message(&self) -> &str {
        match self {
            Self::Timeout(message) | Self::Other(message) => message,
        }
    }

    fn timed_out(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }
}

#[derive(Debug, Clone)]
enum Literal {
    Null,
    Bool(bool),
    Number(Value),
    Text(String),
    Bytes(Vec<u8>),
}

impl Literal {
    fn render(&self) -> String {
        match self {
            Self::Null => "NULL".to_string(),
            Self::Bool(value) => if *value { "1" } else { "0" }.to_string(),
            Self::Number(value) => value.to_string(),
            Self::Text(value) => crate::db::util::escape_json_string(value),
            Self::Bytes(bytes) => {
                let mut rendered = String::with_capacity(2 + bytes.len() * 2);
                rendered.push_str("0x");
                for byte in bytes {
                    rendered.push_str(&format!("{byte:02x}"));
                }
                rendered
            }
        }
    }
}

pub async fn cell_update(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(request): Json<CellUpdateRequest>,
) -> Result<Json<CellUpdateResult>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&request.database),
    )
    .await?;
    let mut lease = opened.lease;
    let mut display_sql = String::new();
    let result = cell_update_inner(&state, &mut lease, &request, &mut display_sql).await;
    match result {
        Ok(affected) => Ok(Json(CellUpdateResult {
            ok: true,
            affected_rows: affected,
            sql_executed: display_sql,
            error: None,
        })),
        Err(error) => {
            if error.timed_out() {
                let _ = state
                    .pools
                    .kill_thread(&session_id, lease.thread_id())
                    .await;
                let thread = lease.thread_id();
                let _ = thread;
                lease.disconnect().await;
            }
            Ok(Json(CellUpdateResult {
                ok: false,
                affected_rows: 0,
                sql_executed: display_sql,
                error: Some(error.message().to_string()),
            }))
        }
    }
}

async fn checked_row_key(
    state: &Arc<AppState>,
    lease: &mut Lease,
    database: &str,
    table: &str,
    primary_key: &serde_json::Map<String, Value>,
) -> Result<Option<RowKey>, RowOpError> {
    let row_key = load_row_key(state, lease, database, table)
        .await
        .map_err(RowOpError::Other)?;
    check_row_key(row_key.as_ref(), primary_key).map_err(RowOpError::Other)?;
    Ok(row_key)
}

async fn update_data_types(
    state: &Arc<AppState>,
    lease: &mut Lease,
    database: &str,
    table: &str,
    primary_key: &serde_json::Map<String, Value>,
    columns: &mut Vec<String>,
) -> Result<HashMap<String, String>, RowOpError> {
    columns.extend(primary_key.keys().cloned());
    column_data_types(state, lease, database, table, columns)
        .await
        .map_err(RowOpError::Other)
}

async fn run_row_statement(
    state: &AppState,
    lease: &mut Lease,
    sql: &str,
    display_sql: &mut String,
) -> Result<i64, RowOpError> {
    *display_sql = sql.to_string();
    match run_statement(lease, sql, state.config.query_max_runtime).await {
        Ok((affected, _)) => Ok(affected),
        Err(ExecFailure::Timeout) => Err(RowOpError::Timeout(format!(
            "Query exceeded the {}-second execution limit",
            state.config.query_max_runtime.as_secs_f64()
        ))),
        Err(error) => Err(RowOpError::Other(error.to_string())),
    }
}

async fn cell_update_inner(
    state: &Arc<AppState>,
    lease: &mut Lease,
    request: &CellUpdateRequest,
    display_sql: &mut String,
) -> Result<i64, RowOpError> {
    let database = request.database.clone();
    let table = request.table.clone();
    let row_key = checked_row_key(state, lease, &database, &table, &request.primary_key).await?;
    let mut columns: Vec<String> = vec![request.column.clone()];
    let data_types = update_data_types(
        state,
        lease,
        &database,
        &table,
        &request.primary_key,
        &mut columns,
    )
    .await?;
    let new_value = coerce_binary(&request.new_value, data_types.get(&request.column));
    let primary_key = coerce_map(&request.primary_key, &data_types);
    let (where_clause, _) = build_where(&primary_key).map_err(RowOpError::Other)?;
    let sql = format!(
        "UPDATE {}.{} SET {} = {} WHERE {}{}",
        quote_ident(&database).map_err(|error| RowOpError::Other(error.to_string()))?,
        quote_ident(&table).map_err(|error| RowOpError::Other(error.to_string()))?,
        quote_ident(&request.column).map_err(|error| RowOpError::Other(error.to_string()))?,
        new_value.render(),
        where_clause,
        if row_key.is_some() { "" } else { " LIMIT 1" }
    );
    run_row_statement(state, lease, &sql, display_sql).await
}

pub async fn row_update(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(request): Json<RowUpdateRequest>,
) -> Result<Json<RowUpdateResult>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&request.database),
    )
    .await?;
    let mut lease = opened.lease;
    let mut display_sql = String::new();
    let result = row_update_inner(&state, &mut lease, &request, &mut display_sql).await;
    match result {
        Ok(affected) => Ok(Json(RowUpdateResult {
            ok: true,
            affected_rows: affected,
            sql_executed: display_sql,
            error: None,
        })),
        Err(error) => {
            if error.timed_out() {
                let _ = state
                    .pools
                    .kill_thread(&session_id, lease.thread_id())
                    .await;
                lease.disconnect().await;
            }
            Ok(Json(RowUpdateResult {
                ok: false,
                affected_rows: 0,
                sql_executed: display_sql,
                error: Some(error.message().to_string()),
            }))
        }
    }
}

async fn row_update_inner(
    state: &Arc<AppState>,
    lease: &mut Lease,
    request: &RowUpdateRequest,
    display_sql: &mut String,
) -> Result<i64, RowOpError> {
    let database = request.database.clone();
    let table = request.table.clone();
    let row_key = checked_row_key(state, lease, &database, &table, &request.primary_key).await?;
    if request.updates.is_empty() {
        return Err(RowOpError::Other("No changes were supplied.".to_string()));
    }
    let mut columns: Vec<String> = request.updates.keys().cloned().collect();
    let data_types = update_data_types(
        state,
        lease,
        &database,
        &table,
        &request.primary_key,
        &mut columns,
    )
    .await?;
    let updates = coerce_map(&request.updates, &data_types);
    let primary_key = coerce_map(&request.primary_key, &data_types);
    let (where_clause, _) = build_where(&primary_key).map_err(RowOpError::Other)?;
    let set_clause = updates
        .iter()
        .map(|(column, value)| {
            Ok(format!(
                "{} = {}",
                quote_ident(column).map_err(|error| RowOpError::Other(error.to_string()))?,
                value.render()
            ))
        })
        .collect::<Result<Vec<_>, RowOpError>>()?
        .join(", ");
    let sql = format!(
        "UPDATE {}.{} SET {set_clause} WHERE {where_clause}{}",
        quote_ident(&database).map_err(|error| RowOpError::Other(error.to_string()))?,
        quote_ident(&table).map_err(|error| RowOpError::Other(error.to_string()))?,
        if row_key.is_some() { "" } else { " LIMIT 1" }
    );
    run_row_statement(state, lease, &sql, display_sql).await
}

pub async fn row_insert(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(request): Json<RowInsertRequest>,
) -> Result<Json<RowInsertResult>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&request.database),
    )
    .await?;
    let mut lease = opened.lease;
    let mut display_sql = String::new();
    let result = row_insert_inner(&state, &mut lease, &request, &mut display_sql).await;
    match result {
        Ok((insert_id, affected)) => Ok(Json(RowInsertResult {
            ok: true,
            insert_id: Some(insert_id),
            affected_rows: affected,
            sql_executed: display_sql,
            error: None,
        })),
        Err(error) => {
            if error.timed_out() {
                let _ = state
                    .pools
                    .kill_thread(&session_id, lease.thread_id())
                    .await;
                lease.disconnect().await;
            }
            Ok(Json(RowInsertResult {
                ok: false,
                insert_id: None,
                affected_rows: 0,
                sql_executed: display_sql,
                error: Some(error.message().to_string()),
            }))
        }
    }
}

async fn row_insert_inner(
    state: &Arc<AppState>,
    lease: &mut Lease,
    request: &RowInsertRequest,
    display_sql: &mut String,
) -> Result<(i64, i64), RowOpError> {
    let columns: Vec<String> = request.values.keys().cloned().collect();
    let data_types = column_data_types(state, lease, &request.database, &request.table, &columns)
        .await
        .map_err(RowOpError::Other)?;
    let values = coerce_map(&request.values, &data_types);
    let sql = if values.is_empty() {
        format!(
            "INSERT INTO {}.{} () VALUES ()",
            quote_ident(&request.database).map_err(|error| RowOpError::Other(error.to_string()))?,
            quote_ident(&request.table).map_err(|error| RowOpError::Other(error.to_string()))?
        )
    } else {
        let column_sql = values
            .keys()
            .map(|column| quote_ident(column).map_err(|error| RowOpError::Other(error.to_string())))
            .collect::<Result<Vec<_>, _>>()?
            .join(", ");
        let value_sql = values
            .values()
            .map(Literal::render)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "INSERT INTO {}.{} ({column_sql}) VALUES ({value_sql})",
            quote_ident(&request.database).map_err(|error| RowOpError::Other(error.to_string()))?,
            quote_ident(&request.table).map_err(|error| RowOpError::Other(error.to_string()))?
        )
    };
    *display_sql = sql.clone();
    match run_statement(lease, &sql, state.config.query_max_runtime).await {
        Ok((affected, insert)) => Ok((insert.unwrap_or(0), affected)),
        Err(ExecFailure::Timeout) => Err(RowOpError::Timeout(format!(
            "Query exceeded the {}-second execution limit",
            state.config.query_max_runtime.as_secs_f64()
        ))),
        Err(error) => Err(RowOpError::Other(error.to_string())),
    }
}

pub async fn row_delete(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(request): Json<RowDeleteRequest>,
) -> Result<Json<RowDeleteResult>, ApiError> {
    if request.primary_keys.len() > 10_000 {
        return Err(crate::api::validation_error(
            "primary_keys",
            "Value error, primary_keys cannot contain more than 10,000 rows",
        ));
    }
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&request.database),
    )
    .await?;
    let mut lease = opened.lease;
    let mut display_sqls: Vec<String> = Vec::new();
    let total = request.primary_keys.len();
    let result = row_delete_inner(&state, &mut lease, &request, &mut display_sqls).await;
    match result {
        Ok(affected) => Ok(Json(RowDeleteResult {
            ok: true,
            affected_rows: affected,
            sql_executed: echo_statements(&display_sqls, total),
            error: None,
        })),
        Err(error) => {
            if error.timed_out() {
                let _ = state
                    .pools
                    .kill_thread(&session_id, lease.thread_id())
                    .await;
                lease.disconnect().await;
            }
            Ok(Json(RowDeleteResult {
                ok: false,
                affected_rows: 0,
                sql_executed: echo_statements(&display_sqls, total),
                error: Some(error.message().to_string()),
            }))
        }
    }
}

async fn row_delete_inner(
    state: &Arc<AppState>,
    lease: &mut Lease,
    request: &RowDeleteRequest,
    display_sqls: &mut Vec<String>,
) -> Result<i64, RowOpError> {
    let database = &request.database;
    let table = &request.table;
    let row_key = load_row_key(state, lease, database, table)
        .await
        .map_err(RowOpError::Other)?;
    let all_keys: Vec<String> = request
        .primary_keys
        .iter()
        .flat_map(|pk| pk.keys().cloned())
        .collect();
    let data_types = column_data_types(state, lease, database, table, &all_keys)
        .await
        .map_err(RowOpError::Other)?;
    let mut statements: Vec<String> = Vec::new();
    for primary_key in &request.primary_keys {
        check_row_key(row_key.as_ref(), primary_key).map_err(RowOpError::Other)?;
        let coerced = coerce_map(primary_key, &data_types);
        let (where_clause, _) = build_where(&coerced).map_err(RowOpError::Other)?;
        let sql = format!(
            "DELETE FROM {}.{} WHERE {where_clause}{}",
            quote_ident(database).map_err(|error| RowOpError::Other(error.to_string()))?,
            quote_ident(table).map_err(|error| RowOpError::Other(error.to_string()))?,
            if row_key.is_some() { "" } else { " LIMIT 1" }
        );
        if display_sqls.len() < ROW_DELETE_MAX_ECHO {
            display_sqls.push(sql.clone());
        }
        statements.push(sql);
    }
    if statements.is_empty() {
        return Ok(0);
    }
    let started = std::time::Instant::now();
    if let Err(error) =
        run_statement(lease, "START TRANSACTION", state.config.query_max_runtime).await
    {
        return Err(match error {
            ExecFailure::Timeout => RowOpError::Timeout(format!(
                "Delete exceeded the {}-second limit and was rolled back.",
                state.config.query_max_runtime.as_secs_f64()
            )),
            other => RowOpError::Other(other.to_string()),
        });
    }
    let mut total = 0i64;
    for statement in &statements {
        if started.elapsed() > state.config.query_max_runtime {
            // The integration test uses this marker to prove this branch ran
            // rather than a statement timeout that returns the same error.
            #[cfg(feature = "test-faults")]
            write_delete_deadline_marker().await;
            let _ = run_statement(lease, "ROLLBACK", state.config.query_max_runtime).await;
            return Err(RowOpError::Timeout(format!(
                "Delete exceeded the {}-second limit and was rolled back.",
                state.config.query_max_runtime.as_secs_f64()
            )));
        }
        match run_statement(lease, statement, state.config.query_max_runtime).await {
            Ok((affected, _)) => total += affected,
            Err(error) => {
                let timed_out = matches!(error, ExecFailure::Timeout);
                let message = error.to_string();
                if !timed_out {
                    let _ = run_statement(lease, "ROLLBACK", state.config.query_max_runtime).await;
                }
                return Err(if timed_out {
                    RowOpError::Timeout(format!(
                        "Delete exceeded the {}-second limit and was rolled back.",
                        state.config.query_max_runtime.as_secs_f64()
                    ))
                } else {
                    RowOpError::Other(message)
                });
            }
        }
    }
    match run_statement(lease, "COMMIT", state.config.query_max_runtime).await {
        Ok(_) => Ok(total),
        Err(error) => {
            let timed_out = matches!(error, ExecFailure::Timeout);
            let message = error.to_string();
            if !timed_out {
                let _ = run_statement(lease, "ROLLBACK", state.config.query_max_runtime).await;
            }
            Err(if timed_out {
                RowOpError::Timeout(format!(
                    "Delete exceeded the {}-second limit and was rolled back.",
                    state.config.query_max_runtime.as_secs_f64()
                ))
            } else {
                RowOpError::Other(message)
            })
        }
    }
}

// This hook is test instrumentation; the rollback branch above is covered.
#[cfg(feature = "test-faults")]
#[cfg_attr(coverage_nightly, coverage(off))]
async fn write_delete_deadline_marker() {
    if let Some(marker) = std::env::var_os("LAGUN_TEST_DELETE_DEADLINE_MARKER") {
        let _ = tokio::fs::write(marker, b"deadline").await;
    }
}

async fn load_row_key(
    state: &Arc<AppState>,
    lease: &mut Lease,
    database: &str,
    table: &str,
) -> Result<Option<RowKey>, String> {
    let sql = ROW_KEY_SQL
        .replace("{database}", &crate::db::util::escape_json_string(database))
        .replace("{table}", &crate::db::util::escape_json_string(table));
    let outcome = run_query(
        lease,
        &sql,
        state.config.query_max_result_rows,
        state.config.query_max_runtime,
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(select_row_key(&outcome.rows))
}

async fn column_data_types(
    state: &Arc<AppState>,
    lease: &mut Lease,
    database: &str,
    table: &str,
    columns: &[String],
) -> Result<HashMap<String, String>, String> {
    let mut names: Vec<&String> = Vec::new();
    for column in columns {
        if !column.is_empty() && !names.contains(&column) {
            names.push(column);
        }
    }
    if names.is_empty() {
        return Ok(HashMap::new());
    }
    let in_list = names
        .iter()
        .map(|name| crate::db::util::escape_json_string(name))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT COLUMN_NAME, DATA_TYPE FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND COLUMN_NAME IN ({in_list})",
        crate::db::util::escape_json_string(database),
        crate::db::util::escape_json_string(table)
    );
    let outcome = run_query(
        lease,
        &sql,
        state.config.query_max_result_rows,
        state.config.query_max_runtime,
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(column_types_from_rows(outcome.rows))
}

fn column_types_from_rows(rows: Vec<Vec<Value>>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for row in rows {
        if let (Some(name), Some(data_type)) = (
            row.first().and_then(Value::as_str),
            row.get(1).and_then(Value::as_str),
        ) {
            map.insert(name.to_string(), data_type.to_lowercase());
        }
    }
    map
}

fn check_row_key(
    row_key: Option<&RowKey>,
    key: &serde_json::Map<String, Value>,
) -> Result<bool, String> {
    if let Some(row_key) = row_key {
        let by_name: HashMap<String, &Value> = key
            .iter()
            .map(|(name, value)| (name.to_lowercase(), value))
            .collect();
        let missing: Vec<&str> = row_key
            .columns
            .iter()
            .filter(|column| !by_name.contains_key(&column.to_lowercase()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "The row key must include {} to target exactly one row.",
                row_key.columns.join(", ")
            ));
        }
        if row_key
            .columns
            .iter()
            .any(|column| by_name[&column.to_lowercase()].is_null())
        {
            return Err("A NULL row-key value cannot identify exactly one row.".to_string());
        }
        return Ok(true);
    }
    if key.is_empty() {
        return Err("A row key is required to target a row.".to_string());
    }
    Ok(false)
}

fn coerce_binary(value: &Value, data_type: Option<&String>) -> Literal {
    if let (Some(data_type), Some(text)) = (data_type, value.as_str())
        && BINARY_DATA_TYPES.contains(&data_type.as_str())
        && let Some(bytes) = crate::db::value::decode_hex_literal(text)
    {
        return Literal::Bytes(bytes);
    }
    literal_from_json(value)
}

fn coerce_map(
    values: &serde_json::Map<String, Value>,
    data_types: &HashMap<String, String>,
) -> std::collections::BTreeMap<String, Literal> {
    values
        .iter()
        .map(|(name, value)| (name.clone(), coerce_binary(value, data_types.get(name))))
        .collect()
}

fn literal_from_json(value: &Value) -> Literal {
    match value {
        Value::Null => Literal::Null,
        Value::Bool(flag) => Literal::Bool(*flag),
        Value::Number(_) => Literal::Number(value.clone()),
        Value::String(text) => Literal::Text(text.clone()),
        other => Literal::Text(other.to_string()),
    }
}

fn build_where(
    primary_key: &std::collections::BTreeMap<String, Literal>,
) -> Result<(String, ()), String> {
    let mut clauses = Vec::new();
    for (column, value) in primary_key {
        let quoted = quote_ident(column).map_err(|error| error.to_string())?;
        match value {
            Literal::Null => clauses.push(format!("{quoted} IS NULL")),
            other => clauses.push(format!("{quoted} = {}", other.render())),
        }
    }
    Ok((clauses.join(" AND "), ()))
}

fn echo_statements(statements: &[String], total: usize) -> String {
    let joined = statements.join(";\n");
    let omitted = total.saturating_sub(statements.len());
    if omitted > 0 {
        format!("{joined}\n-- … {omitted} more statement(s) omitted")
    } else {
        joined
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn literal_and_coercion_cover_json_types() {
        assert!(matches!(literal_from_json(&Value::Null), Literal::Null));
        assert!(matches!(
            literal_from_json(&json!(true)),
            Literal::Bool(true)
        ));
        assert!(matches!(literal_from_json(&json!(7)), Literal::Number(_)));
        assert!(matches!(literal_from_json(&json!("x")), Literal::Text(_)));
        assert!(matches!(
            literal_from_json(&json!({"x": 1})),
            Literal::Text(_)
        ));

        let types = HashMap::from([("blob".to_string(), "blob".to_string())]);
        let bytes = coerce_binary(&json!("0x6869"), types.get("blob"));
        assert!(matches!(bytes, Literal::Bytes(_)));
        if let Literal::Bytes(bytes) = bytes {
            assert_eq!(bytes, vec![0x68, 0x69]);
        }
        assert!(matches!(
            coerce_binary(&json!("plain"), types.get("blob")),
            Literal::Text(_)
        ));
        assert!(matches!(
            coerce_binary(&json!("plain"), None),
            Literal::Text(_)
        ));
    }

    #[test]
    fn coerce_map_and_where_cover_null_and_values() {
        let types = HashMap::from([("id".to_string(), "int".to_string())]);
        let map = json!({"id": 1, "name": null})
            .as_object()
            .expect("object")
            .clone();
        let coerced = coerce_map(&map, &types);
        assert!(matches!(coerced.get("id"), Some(Literal::Number(_))));
        assert!(matches!(coerced.get("name"), Some(Literal::Null)));

        let where_sql = build_where(&coerced).expect("where");
        assert!(where_sql.0.contains("`id` = 1"), "{where_sql:?}");
        assert!(where_sql.0.contains("`name` IS NULL"), "{where_sql:?}");

        let invalid = BTreeMap::from([("bad\0column".to_string(), Literal::Text("x".into()))]);
        assert!(build_where(&invalid).is_err());
    }

    #[test]
    fn echo_statements_reports_omitted_count() {
        assert_eq!(echo_statements(&[], 0), "");
        assert_eq!(echo_statements(&["SELECT 1".into()], 1), "SELECT 1");
        let echo = echo_statements(&["SELECT 1".into(), "SELECT 2".into()], 4);
        assert!(echo.contains("2 more statement(s) omitted"), "{echo}");
    }

    #[test]
    fn literals_render_each_json_shape() {
        assert_eq!(Literal::Null.render(), "NULL");
        assert_eq!(Literal::Bool(true).render(), "1");
        assert_eq!(Literal::Bool(false).render(), "0");
        assert_eq!(Literal::Number(json!(7)).render(), "7");
        assert_eq!(Literal::Text("O'Brien".into()).render(), "'O''Brien'");
        assert_eq!(
            Literal::Text("back\\slash".into()).render(),
            "CONVERT(0x6261636b5c736c617368 USING utf8mb4)"
        );
        assert_eq!(Literal::Bytes(vec![0, 255]).render(), "0x00ff");
    }

    #[test]
    fn row_keys_require_complete_non_null_columns() {
        let key = RowKey {
            columns: vec!["id".into(), "tenant".into()],
            kind: "primary".into(),
        };
        let full = json!({"ID": 1, "Tenant": "a"}).as_object().unwrap().clone();
        assert!(check_row_key(Some(&key), &full).unwrap());

        let missing = json!({"id": 1}).as_object().unwrap().clone();
        let error = check_row_key(Some(&key), &missing).unwrap_err();
        assert!(error.contains("id, tenant"), "{error}");
        let null = json!({"id": null, "tenant": "a"})
            .as_object()
            .unwrap()
            .clone();
        assert!(
            check_row_key(Some(&key), &null)
                .unwrap_err()
                .contains("NULL")
        );

        let empty = serde_json::Map::new();
        assert!(check_row_key(None, &empty).is_err());
        assert!(!check_row_key(None, &full).unwrap());
    }

    #[test]
    fn binary_coercion_requires_a_binary_column_and_hex_text() {
        for kind in BINARY_DATA_TYPES {
            let types = HashMap::from([("col".to_string(), kind.to_string())]);
            assert!(
                matches!(
                    coerce_binary(&json!("0x00ff"), types.get("col")),
                    Literal::Bytes(bytes) if bytes == vec![0, 255]
                ),
                "{kind}"
            );
        }
        let text_type = HashMap::from([("col".to_string(), "varchar".to_string())]);
        assert!(matches!(
            coerce_binary(&json!("0x00ff"), text_type.get("col")),
            Literal::Text(_)
        ));
        assert!(matches!(coerce_binary(&json!(7), None), Literal::Number(_)));
    }

    #[test]
    fn row_operation_errors_report_messages_and_timeouts() {
        let timeout = RowOpError::Timeout("slow".into());
        assert_eq!(timeout.message(), "slow");
        assert!(timeout.timed_out());
        let other = RowOpError::Other("bad".into());
        assert_eq!(other.message(), "bad");
        assert!(!other.timed_out());
    }

    #[test]
    fn column_type_rows_skip_incomplete_cells() {
        let rows = vec![
            vec![Value::Null, serde_json::json!("x")],
            vec![serde_json::json!("a")],
            vec![serde_json::json!("b"), serde_json::json!("VARCHAR")],
        ];
        let map = column_types_from_rows(rows);
        assert_eq!(map.get("b").map(String::as_str), Some("varchar"));
        assert!(!map.contains_key("a"));
    }
}
