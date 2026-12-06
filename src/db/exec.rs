//! Statement execution on a leased MySQL connection.

use std::time::{Duration, Instant};

use mysql_async::prelude::Queryable;

use crate::db::pool::Lease;
use crate::db::value::{columns_to_names, row_to_json as serialize_row};

#[derive(Debug)]
pub enum ExecFailure {
    Timeout,
    Cancelled,
    Mysql(String),
}

impl std::fmt::Display for ExecFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => formatter.write_str("Query timed out"),
            Self::Cancelled => formatter.write_str("Query cancelled"),
            Self::Mysql(message) => formatter.write_str(message),
        }
    }
}

#[derive(Debug, Default)]
pub struct ExecOutcome {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub affected_rows: Option<i64>,
    pub insert_id: Option<i64>,
    pub truncated: bool,
    pub setup_ms: f64,
    pub execute_ms: f64,
    pub fetch_ms: f64,
    pub value_serialize_ms: f64,
}

pub async fn set_database(lease: &mut Lease, database: &str) -> Result<(), ExecFailure> {
    let quoted = crate::db::util::quote_ident(database)
        .map_err(|error| ExecFailure::Mysql(error.to_string()))?;
    lease
        .conn()
        .query_drop(format!("USE {quoted}"))
        .await
        .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))
}

pub async fn run_query(
    lease: &mut Lease,
    sql: &str,
    max_rows: u64,
    max_runtime: Duration,
) -> Result<ExecOutcome, ExecFailure> {
    let setup_started = Instant::now();
    let _ = setup_started;
    let started = Instant::now();
    let _outcome = ExecOutcome::default();
    let conn = lease.conn();
    let result = tokio::time::timeout(max_runtime, async {
        let mut query_result = conn
            .query_iter(sql)
            .await
            .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))?;
        let columns = columns_to_names(query_result.columns_ref());
        let execute_ms = elapsed_ms(started);
        if columns.is_empty() {
            let affected = query_result.affected_rows();
            let insert = query_result.last_insert_id();
            return Ok(ExecOutcome {
                columns,
                affected_rows: Some(affected as i64),
                insert_id: Some(insert.unwrap_or(0) as i64),
                execute_ms,
                ..ExecOutcome::default()
            });
        }

        let mut rows = Vec::new();
        let mut truncated = false;
        let fetch_started = Instant::now();
        while let Some(row) = query_result
            .next()
            .await
            .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))?
        {
            if rows.len() as u64 >= max_rows {
                truncated = true;
                break;
            }
            rows.push(serialize_row(&row));
        }
        let fetch_ms = elapsed_ms(fetch_started);
        if truncated {
            query_result
                .drop_result()
                .await
                .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))?;
        }
        Ok(ExecOutcome {
            columns,
            rows,
            affected_rows: None,
            insert_id: None,
            truncated,
            execute_ms,
            fetch_ms,
            value_serialize_ms: fetch_ms,
            ..ExecOutcome::default()
        })
    })
    .await;
    match result {
        Ok(Ok(outcome)) => Ok(outcome),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(ExecFailure::Timeout),
    }
}

/// Execute a statement that must not return rows, returning affected rows.
pub async fn run_statement(
    lease: &mut Lease,
    sql: &str,
    max_runtime: Duration,
) -> Result<(i64, Option<i64>), ExecFailure> {
    let conn = lease.conn();
    let result = tokio::time::timeout(max_runtime, async {
        let query_result = conn
            .query_iter(sql)
            .await
            .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))?;
        if !query_result.columns_ref().is_empty() {
            query_result
                .drop_result()
                .await
                .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))?;
            return Ok((0, None));
        }
        let affected = query_result.affected_rows() as i64;
        let insert = query_result.last_insert_id().map(|value| value as i64);
        Ok((affected, insert))
    })
    .await;
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(ExecFailure::Timeout),
    }
}

/// Execute a statement and drain any result sets.
pub async fn run_drop(
    lease: &mut Lease,
    sql: &str,
    max_runtime: Duration,
) -> Result<(), ExecFailure> {
    let conn = lease.conn();
    let result = tokio::time::timeout(max_runtime, async {
        let query_result = conn
            .query_iter(sql)
            .await
            .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))?;
        query_result
            .drop_result()
            .await
            .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))
    })
    .await;
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(ExecFailure::Timeout),
    }
}

/// Query that returns a single row of scalar values (used by probes and schema
/// introspection). Values are already JSON-serialized.
pub async fn run_row(
    lease: &mut Lease,
    sql: &str,
    max_runtime: Duration,
) -> Result<Vec<serde_json::Value>, ExecFailure> {
    let outcome = run_query(lease, sql, 100_000, max_runtime).await?;
    Ok(outcome.rows.into_iter().next().unwrap_or_default())
}

pub async fn run_rows(
    lease: &mut Lease,
    sql: &str,
    max_runtime: Duration,
) -> Result<Vec<Vec<serde_json::Value>>, ExecFailure> {
    Ok(run_query(lease, sql, 1_000_000, max_runtime).await?.rows)
}

pub fn format_mysql_error(error: &mysql_async::Error) -> String {
    match error {
        mysql_async::Error::Server(server) => {
            format!("({}, {:?})", server.code, server.message)
        }
        other => other.to_string(),
    }
}

pub fn elapsed_ms(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0
}
