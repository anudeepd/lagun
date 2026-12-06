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

#[cfg(feature = "test-faults")]
fn parse_injected_fault(spec: &str, sql: &str) -> Option<ExecFailure> {
    for rule in spec.split('|') {
        let Some((kind, needle)) = rule.split_once(':') else {
            continue;
        };
        if !needle.is_empty() && sql.contains(needle) {
            return Some(match kind {
                "timeout" => ExecFailure::Timeout,
                "cancelled" => ExecFailure::Cancelled,
                _ => ExecFailure::Mysql(format!("injected SQL fault: {kind}")),
            });
        }
    }
    None
}

#[cfg(feature = "test-faults")]
fn injected_fault(sql: &str) -> Option<ExecFailure> {
    let spec = std::env::var("LAGUN_TEST_FAULT").ok()?;
    parse_injected_fault(&spec, sql)
}

#[cfg(not(feature = "test-faults"))]
fn injected_fault(_: &str) -> Option<ExecFailure> {
    None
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

/// Execute a statement and return every result set it produces.
///
/// MySQL returns several sets for `CALL` and for dynamic `EXECUTE`. Column-less
/// result sets carry the affected-row metadata that a write needs, so they are
/// kept when the statement returns no rows at all. The sequential script
/// endpoint uses this to show each set in its own result tab; the normal query
/// endpoint keeps its historical single-set response.
pub async fn run_query_sets(
    lease: &mut Lease,
    sql: &str,
    max_rows: u64,
    max_runtime: Duration,
) -> Result<Vec<ExecOutcome>, ExecFailure> {
    if let Some(fault) = injected_fault(sql) {
        return Err(fault);
    }
    let started = Instant::now();
    let conn = lease.conn();
    let result = tokio::time::timeout(max_runtime, async {
        let mut query_result = conn
            .query_iter(sql)
            .await
            .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))?;
        let mut outcomes = Vec::new();
        let mut empty_outcome: Option<ExecOutcome> = None;
        loop {
            if query_result.columns_ref().is_empty() {
                // A column-less OK set: a write, or an intermediate packet in a
                // CALL. Keep the metadata only when the statement has no rows;
                // otherwise the row sets are what the user wants to see.
                let affected = query_result.affected_rows() as i64;
                let insert = query_result.last_insert_id().map(|value| value as i64);
                let execute_ms = elapsed_ms(started);
                if outcomes.is_empty() {
                    empty_outcome = Some(ExecOutcome {
                        columns: Vec::new(),
                        rows: Vec::new(),
                        affected_rows: Some(affected),
                        insert_id: insert,
                        execute_ms,
                        ..ExecOutcome::default()
                    });
                }
                if query_result.is_empty() {
                    break;
                }
                // Draining it advances the result cursor to the next set.
                let _: Vec<mysql_async::Row> = query_result
                    .collect()
                    .await
                    .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))?;
                continue;
            }
            let columns = columns_to_names(query_result.columns_ref());
            let execute_ms = elapsed_ms(started);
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
            outcomes.push(ExecOutcome {
                columns,
                rows,
                affected_rows: None,
                insert_id: None,
                truncated,
                execute_ms,
                fetch_ms,
                value_serialize_ms: fetch_ms,
                ..ExecOutcome::default()
            });
            if truncated {
                // Leave the rest of the server response in a known state before
                // the pool resets the connection.
                query_result
                    .drop_result()
                    .await
                    .map_err(|error| ExecFailure::Mysql(format_mysql_error(&error)))?;
                break;
            }
            if query_result.is_empty() {
                break;
            }
        }
        Ok((outcomes, empty_outcome))
    })
    .await;
    match result {
        Ok(Ok((mut outcomes, empty_outcome))) => {
            if outcomes.is_empty()
                && let Some(outcome) = empty_outcome
            {
                outcomes.push(outcome);
            }
            Ok(outcomes)
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err(ExecFailure::Timeout),
    }
}

pub async fn run_query(
    lease: &mut Lease,
    sql: &str,
    max_rows: u64,
    max_runtime: Duration,
) -> Result<ExecOutcome, ExecFailure> {
    if let Some(fault) = injected_fault(sql) {
        return Err(fault);
    }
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
    if let Some(fault) = injected_fault(sql) {
        return Err(fault);
    }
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
/// Query that returns a single row of scalar values (used by probes and schema
/// introspection). Values are already JSON-serialized.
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

#[cfg(all(test, feature = "test-faults"))]
mod test_faults {
    use super::*;

    #[test]
    fn injected_fault_parsing_covers_kinds_and_skips_bad_rules() {
        assert!(matches!(
            parse_injected_fault("timeout:SELECT", "SELECT 1"),
            Some(ExecFailure::Timeout)
        ));
        assert!(matches!(
            parse_injected_fault("cancelled:SELECT", "SELECT 1"),
            Some(ExecFailure::Cancelled)
        ));
        assert!(matches!(
            parse_injected_fault("mysql:SELECT", "SELECT 1"),
            Some(ExecFailure::Mysql(_))
        ));
        assert!(parse_injected_fault("timeout:INSERT", "SELECT 1").is_none());
        assert!(parse_injected_fault("badrule|:pattern|timeout:", "SELECT 1").is_none());
    }
}
