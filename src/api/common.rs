//! Helpers shared by database-backed handlers.

use std::sync::Arc;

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

pub fn exec_error(error: ExecFailure) -> ApiError {
    ApiError::internal(error.to_string())
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn bad_request_display(error: impl std::fmt::Display) -> ApiError {
    ApiError::bad_request(error.to_string())
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn internal_display(error: impl std::fmt::Display) -> ApiError {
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

pub fn header_value_or(value: &str, fallback: &'static str) -> axum::http::HeaderValue {
    axum::http::HeaderValue::from_str(value)
        .unwrap_or_else(|_| axum::http::HeaderValue::from_static(fallback))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cell_accessors_cover_json_scalars() {
        assert_eq!(cell_string(Some(&json!("text"))), Some("text".into()));
        assert_eq!(cell_string(Some(&json!(42))), Some("42".into()));
        assert_eq!(cell_string(Some(&json!(true))), Some("1".into()));
        assert_eq!(cell_string(Some(&json!(false))), Some("0".into()));
        assert_eq!(cell_string(Some(&json!(null))), None);
        assert_eq!(cell_string(Some(&json!([1]))), None);
        assert_eq!(cell_string(None), None);
        assert_eq!(cell_string_required(None), "");
        assert_eq!(cell_string_required(Some(&json!("x"))), "x");

        assert_eq!(cell_i64(Some(&json!(42))), Some(42));
        assert_eq!(cell_i64(Some(&json!("42"))), Some(42));
        assert_eq!(cell_i64(Some(&json!("4.2"))), None);
        assert_eq!(cell_i64(Some(&json!(true))), None);
        assert_eq!(cell_i64(None), None);
    }

    #[test]
    fn sql_escaping_covers_special_characters() {
        assert_eq!(escape_sql_string("plain"), "'plain'");
        assert_eq!(escape_sql_string("O'Brien"), "'O''Brien'");
        assert_eq!(escape_sql_string("a\\b"), "'a\\\\b'");
        assert_eq!(escape_sql_string("a\0b"), "'a\\0b'");
        assert_eq!(escape_sql_string("a\u{1a}b"), "'a\\Zb'");
        assert_eq!(escape_sql_string("a\nb"), "'a\\nb'");
        assert_eq!(escape_sql_string("a\rb"), "'a\\rb'");
    }

    #[test]
    fn identifiers_and_exec_errors_map_to_api_errors() {
        assert_eq!(quote_ident("items").unwrap(), "`items`");
        assert_eq!(quote_ident("a`b").unwrap(), "`a``b`");
        assert_eq!(
            quote_ident("").unwrap_err().status,
            axum::http::StatusCode::BAD_REQUEST
        );
        let error = exec_error(ExecFailure::Timeout);
        assert_eq!(error.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.to_string(), "Query timed out");
        let error = exec_error(ExecFailure::Cancelled);
        assert_eq!(error.to_string(), "Query cancelled");
        let error = exec_error(ExecFailure::Mysql("boom".into()));
        assert_eq!(error.to_string(), "boom");
    }
}

#[cfg(test)]
mod header_tests {
    use axum::http::{HeaderValue, header};

    use super::*;

    #[test]
    fn header_value_or_uses_the_fallback_for_invalid_values() {
        let value = header_value_or("application/json", "application/octet-stream");
        assert_eq!(value, HeaderValue::from_static("application/json"));
        let fallback = header_value_or("bad\nvalue", "application/octet-stream");
        assert_eq!(
            fallback,
            HeaderValue::from_static("application/octet-stream")
        );
        let _ = header::CONTENT_TYPE;
    }
}
