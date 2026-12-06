//! Helpers shared by database-backed handlers.

use std::sync::Arc;
use std::time::Duration;

use crate::db::exec::{ExecFailure, run_query, run_statement};
use crate::db::pool::Lease;
use crate::error::ApiError;
use crate::state::{AppState, require_db_scope};

pub struct SessionLease {
    pub session: crate::models::SessionRead,
    pub lease: Lease,
}

pub async fn open_session(
    state: &AppState,
    session_id: &str,
    acting: Option<&str>,
    database: Option<&str>,
) -> Result<SessionLease, ApiError> {
    let session = state
        .store
        .get_session(session_id, acting)
        .await?
        .ok_or_else(|| ApiError::not_found("Session not found"))?;
    require_db_scope(&session, database)?;
    let lease = state
        .pools
        .acquire(session_id, acting)
        .await
        .map_err(ApiError::from)?;
    Ok(SessionLease { session, lease })
}

pub async fn rows(
    state: &Arc<AppState>,
    lease: &mut Lease,
    sql: &str,
) -> Result<Vec<Vec<serde_json::Value>>, ApiError> {
    match run_query(
        lease,
        sql,
        state.config.query_max_result_rows,
        state.config.query_max_runtime,
    )
    .await
    {
        Ok(outcome) => Ok(outcome.rows),
        Err(error) => Err(exec_error(error)),
    }
}

pub async fn statement(
    state: &Arc<AppState>,
    lease: &mut Lease,
    sql: &str,
) -> Result<i64, ApiError> {
    match run_statement(lease, sql, state.config.query_max_runtime).await {
        Ok((affected, _)) => Ok(affected),
        Err(error) => Err(exec_error(error)),
    }
}

pub async fn timed_statement(
    _state: &Arc<AppState>,
    lease: &mut Lease,
    sql: &str,
    timeout: Duration,
) -> Result<i64, ApiError> {
    match run_statement(lease, sql, timeout).await {
        Ok((affected, _)) => Ok(affected),
        Err(error) => Err(exec_error(error)),
    }
}

pub fn exec_error(error: ExecFailure) -> ApiError {
    ApiError::internal(error.to_string())
}

pub fn cell_string(value: Option<&serde_json::Value>) -> Option<String> {
    match value? {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::Bool(flag) => Some(if *flag { "1" } else { "0" }.to_string()),
        _ => None,
    }
}

pub fn cell_string_required(value: Option<&serde_json::Value>) -> String {
    cell_string(value).unwrap_or_default()
}

pub fn cell_i64(value: Option<&serde_json::Value>) -> Option<i64> {
    match value? {
        serde_json::Value::Number(number) => number.as_i64(),
        serde_json::Value::String(text) => text.parse::<i64>().ok(),
        _ => None,
    }
}

pub fn escape_sql_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for character in value.chars() {
        match character {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            '\0' => out.push_str("\\0"),
            '\u{1a}' => out.push_str("\\Z"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(character),
        }
    }
    out.push('\'');
    out
}

pub fn quote_ident(name: &str) -> Result<String, ApiError> {
    crate::db::util::quote_ident(name).map_err(|error| ApiError::bad_request(error.to_string()))
}
