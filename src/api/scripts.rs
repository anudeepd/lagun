//! Large write scripts and sequential script execution.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Extension, Path, State};
use serde_json::Value;

use crate::auth::Identity;
use crate::db::exec::{ExecFailure, run_query, run_query_sets, run_statement};
use crate::db::pool::Lease;
use crate::error::ApiError;
use crate::models::{
    QueryKillResult, QueryResult, QueryTimings, ScriptQueryError, ScriptQueryRequest,
    ScriptQueryResult, ScriptQueryValidationResult, SequentialScriptRequest,
    SequentialScriptResult, SequentialScriptResultSet,
};
use crate::state::{AppState, effective_scope, require_db_scope};

use super::common::{open_session, quote_ident};
use super::validation_error;

const NONTRANSACTIONAL_ENGINES: [&str; 7] = [
    "MYISAM",
    "MEMORY",
    "CSV",
    "ARCHIVE",
    "BLACKHOLE",
    "FEDERATED",
    "MERGE",
];
const WRITE_KINDS: [&str; 3] = ["INSERT", "UPDATE", "DELETE"];
const SCOPE_FAIL_CLOSED_KINDS: [&str; 19] = [
    "INSERT",
    "UPDATE",
    "DELETE",
    "REPLACE",
    "MERGE",
    "CREATE",
    "DROP",
    "ALTER",
    "TRUNCATE",
    "RENAME",
    "LOAD",
    "LOCK",
    "CALL",
    "PREPARE",
    "EXECUTE",
    "DEALLOCATE",
    "GRANT",
    "REVOKE",
    "WITH",
];
const SCOPE_TARGETLESS_OK: [&str; 11] = [
    "CREATE", "DROP", "ALTER", "TRUNCATE", "RENAME", "LOAD", "LOCK", "INSERT", "UPDATE", "DELETE",
    "REPLACE",
];

pub async fn validate_script(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(request): Json<ScriptQueryRequest>,
) -> Result<Json<ScriptQueryValidationResult>, ApiError> {
    if request.mode != "transaction" {
        return Err(validation_error("mode", "Input should be 'transaction'"));
    }
    let opened = open_session(&state, &session_id, identity.username.as_deref(), None).await?;
    let current_database = request
        .database
        .clone()
        .or_else(|| opened.session.default_db.clone());
    require_db_scope(&opened.session, current_database.as_deref())?;
    let (statements, error) = statements_from_request(&request, &state)?;
    if let Some(error) = error {
        return Ok(Json(ScriptQueryValidationResult {
            ok: false,
            statement_count: 0,
            operation_counts: BTreeMap::new(),
            rejected_statement_index: None,
            rejected_statement_preview: None,
            error: Some(error),
        }));
    }
    let statements = statements.unwrap_or_default();
    let validation = validate_statements(&statements, &state);
    if !validation.ok {
        return Ok(Json(validation));
    }
    if let Some((index, preview, error)) = script_scope_error(
        &statements,
        effective_scope(&opened.session),
        current_database.as_deref(),
    ) {
        return Ok(Json(ScriptQueryValidationResult {
            ok: false,
            statement_count: statements.len(),
            operation_counts: validation.operation_counts,
            rejected_statement_index: Some(index),
            rejected_statement_preview: Some(preview),
            error: Some(error),
        }));
    }
    let mut lease = opened.lease;
    if let Some(database) = &request.database {
        use_database(&mut lease, database, state.config.query_max_runtime)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
    }
    if let Some((index, preview, error)) =
        check_transactional_targets(&state, &mut lease, &statements, current_database.as_deref())
            .await?
    {
        return Ok(Json(ScriptQueryValidationResult {
            ok: false,
            statement_count: statements.len(),
            operation_counts: validation.operation_counts,
            rejected_statement_index: Some(index),
            rejected_statement_preview: Some(preview),
            error: Some(error),
        }));
    }
    Ok(Json(validation))
}

pub async fn execute_script(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(request): Json<ScriptQueryRequest>,
) -> Result<Json<ScriptQueryResult>, ApiError> {
    if request.mode != "transaction" {
        return Err(validation_error("mode", "Input should be 'transaction'"));
    }
    let started = Instant::now();
    let opened = open_session(&state, &session_id, identity.username.as_deref(), None).await?;
    let current_database = request
        .database
        .clone()
        .or_else(|| opened.session.default_db.clone());
    require_db_scope(&opened.session, current_database.as_deref())?;
    let (statements, request_error) = statements_from_request(&request, &state)?;
    if let Some(error) = request_error {
        return Ok(Json(script_failure(
            &request.execution_id,
            0,
            0,
            started,
            None,
            None,
            false,
            error,
        )));
    }
    let statements = statements.unwrap_or_default();
    let validation = validate_statements(&statements, &state);
    if !validation.ok {
        return Ok(Json(script_failure(
            &request.execution_id,
            0,
            0,
            started,
            validation.rejected_statement_index,
            validation.rejected_statement_preview,
            false,
            validation.error.expect("validation error"),
        )));
    }
    if let Some((index, preview, error)) = script_scope_error(
        &statements,
        effective_scope(&opened.session),
        current_database.as_deref(),
    ) {
        return Ok(Json(script_failure(
            &request.execution_id,
            0,
            0,
            started,
            Some(index),
            Some(preview),
            false,
            error,
        )));
    }
    let mut lease = opened.lease;
    if let Some(database) = &request.database {
        use_database(&mut lease, database, state.config.query_max_runtime)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
    }
    if let Some((index, preview, error)) =
        check_transactional_targets(&state, &mut lease, &statements, current_database.as_deref())
            .await?
    {
        return Ok(Json(script_failure(
            &request.execution_id,
            0,
            0,
            started,
            Some(index),
            Some(preview),
            false,
            error,
        )));
    }

    if state.queries.has_bulk(&session_id) {
        return Ok(Json(script_failure(
            &request.execution_id,
            0,
            0,
            started,
            None,
            None,
            false,
            script_error(
                "BULK_ALREADY_RUNNING",
                "A large write script is already active for this session.",
                "Only one large write script may run per session.",
                "Wait for the active run to finish or cancel it.",
            ),
        )));
    }
    let (active, key) = state
        .queries
        .begin(
            &session_id,
            Some(&request.execution_id),
            identity.username.as_deref().unwrap_or("local"),
            request.database.clone(),
            request.tab_id.clone(),
            &request
                .sql
                .clone()
                .unwrap_or_else(|| request.statements.clone().unwrap_or_default().join("; ")),
            "bulk",
        )
        .map_err(|_| ApiError::conflict("Query execution ID is already active"))?;
    let guard = ScriptGuard {
        registry: state.queries.clone(),
        key: Some(key),
    };
    if active.set_thread(lease.thread_id()) || active.is_cancelled() {
        return Ok(Json(script_failure(
            &request.execution_id,
            0,
            0,
            started,
            None,
            None,
            false,
            script_error(
                "CANCELLED",
                "Large write script was cancelled.",
                "The execution was cancelled before it started.",
                "Run it again.",
            ),
        )));
    }

    let original_timeout = match run_query(
        &mut lease,
        "SELECT @@innodb_lock_wait_timeout",
        state.config.query_max_result_rows,
        state.config.query_max_runtime,
    )
    .await
    {
        Ok(outcome) => outcome
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(Value::as_i64)
            .unwrap_or(50),
        Err(error) => {
            return Ok(Json(script_failure(
                &request.execution_id,
                0,
                0,
                started,
                None,
                None,
                false,
                script_error(
                    "SCRIPT_EXECUTION_FAILED",
                    "Large write script failed and was rolled back.",
                    &format!("Could not read the lock wait timeout: {error}"),
                    "Fix the connection and run the script again.",
                ),
            )));
        }
    };
    if let Err(error) = run_statement(
        &mut lease,
        &format!(
            "SET SESSION innodb_lock_wait_timeout={}",
            state.config.bulk_lock_wait_timeout
        ),
        state.config.query_max_runtime,
    )
    .await
    {
        return Ok(Json(script_failure(
            &request.execution_id,
            0,
            0,
            started,
            None,
            None,
            false,
            script_error(
                "SCRIPT_EXECUTION_FAILED",
                "Large write script failed and was rolled back.",
                &error.to_string(),
                "Fix the failing statement and run the script again.",
            ),
        )));
    }
    if let Err(error) = run_statement(
        &mut lease,
        "START TRANSACTION",
        state.config.query_max_runtime,
    )
    .await
    {
        return Ok(Json(script_failure(
            &request.execution_id,
            0,
            0,
            started,
            None,
            None,
            false,
            script_error(
                "SCRIPT_EXECUTION_FAILED",
                "Large write script failed and was rolled back.",
                &error.to_string(),
                "Try again.",
            ),
        )));
    }

    let deadline = started + state.config.bulk_max_runtime;
    let mut executed = 0usize;
    let mut affected = 0i64;
    let mut failed_index: Option<usize> = None;
    let mut failed_preview: Option<String> = None;
    let mut failure: Option<ScriptQueryError> = None;
    let mut timed_out = false;
    for (index, statement) in statements.iter().enumerate() {
        if Instant::now() > deadline || active.is_cancelled() {
            failed_index = Some(index);
            failed_preview = Some(preview_statement(statement));
            failure = Some(if active.is_cancelled() {
                script_error(
                    "CANCELLED",
                    "Large write script was cancelled.",
                    "The execution was cancelled while it was running.",
                    "Run it again.",
                )
            } else {
                script_error(
                    "MAX_RUNTIME_EXCEEDED",
                    "Large write script exceeded the max runtime and was rolled back.",
                    "The script ran past the configured deadline.",
                    "Split the script into smaller batches or raise LAGUN_BULK_MAX_RUNTIME_SECONDS.",
                )
            });
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match run_statement(&mut lease, statement, remaining).await {
            Ok((rows, _)) => {
                executed += 1;
                affected += rows.max(0);
            }
            Err(error) => {
                failed_index = Some(index);
                failed_preview = Some(preview_statement(statement));
                let message = error.to_string();
                let is_timeout = matches!(error, ExecFailure::Timeout);
                timed_out = is_timeout;
                let is_lock = message.contains("1205")
                    || message.to_lowercase().contains("lock wait timeout");
                failure = Some(if is_timeout {
                    script_error(
                        "MAX_RUNTIME_EXCEEDED",
                        "Large write script exceeded the max runtime and was rolled back.",
                        &format!("Statement {} failed: {message}", index + 1),
                        "Split the script into smaller batches or raise LAGUN_BULK_MAX_RUNTIME_SECONDS.",
                    )
                } else if is_lock {
                    script_error(
                        "LOCK_WAIT_TIMEOUT",
                        "Large write script could not finish because a row was locked.",
                        &format!("Statement {} failed: {message}", index + 1),
                        "Try again later, reduce the script, or run during a quieter window.",
                    )
                } else {
                    script_error(
                        "SCRIPT_EXECUTION_FAILED",
                        "Large write script failed and was rolled back.",
                        &format!("Statement {} failed: {message}", index + 1),
                        "Fix the failing statement and run the script again.",
                    )
                });
                break;
            }
        }
    }

    let failure = if timed_out {
        let _ = state
            .pools
            .kill_thread(&session_id, lease.thread_id())
            .await;
        lease.disconnect().await;
        failure
    } else {
        let failure = if failure.is_none() {
            match run_statement(&mut lease, "COMMIT", state.config.query_max_runtime).await {
                Ok(_) => None,
                Err(error) => Some(script_error(
                    "SCRIPT_EXECUTION_FAILED",
                    "Large write script failed and was rolled back.",
                    &format!("Commit failed: {error}"),
                    "Fix the failing statement and run the script again.",
                )),
            }
        } else {
            let _ = run_statement(&mut lease, "ROLLBACK", Duration::from_secs(5)).await;
            failure
        };
        let _ = run_statement(
            &mut lease,
            &format!("SET SESSION innodb_lock_wait_timeout={original_timeout}"),
            Duration::from_secs(5),
        )
        .await;
        failure
    };
    drop(guard);
    let rolled_back = failure.is_some() && executed > 0;
    Ok(Json(ScriptQueryResult {
        ok: failure.is_none(),
        execution_id: request.execution_id,
        statements_executed: executed,
        affected_rows: affected,
        exec_time_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
        failed_statement_index: failed_index,
        failed_statement_preview: failed_preview,
        rolled_back,
        error: failure,
    }))
}

pub async fn execute_sequential(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(request): Json<SequentialScriptRequest>,
) -> Result<Json<SequentialScriptResult>, ApiError> {
    let started = Instant::now();
    let opened = open_session(&state, &session_id, identity.username.as_deref(), None).await?;
    let current_database = request
        .database
        .clone()
        .or_else(|| opened.session.default_db.clone());
    require_db_scope(&opened.session, current_database.as_deref())?;
    let statements =
        match crate::sql::split::split_sql_script(&request.sql, state.config.bulk_max_body_bytes) {
            Ok(statements) => statements,
            Err(error) => {
                return Ok(Json(SequentialScriptResult {
                    ok: false,
                    execution_id: request.execution_id,
                    statement_count: 0,
                    statements_executed: 0,
                    exec_time_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
                    failed_statement_index: None,
                    error: Some(error.to_string()),
                    result_sets: Vec::new(),
                }));
            }
        };
    for statement in &statements {
        let scoped = crate::sql::require_scope(
            statement,
            current_database.as_deref(),
            effective_scope(&opened.session).as_ref(),
            false,
        );
        if let Err(error) = scoped {
            return Ok(Json(SequentialScriptResult {
                ok: false,
                execution_id: request.execution_id,
                statement_count: statements.len(),
                statements_executed: 0,
                exec_time_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
                failed_statement_index: Some(0),
                error: Some(error.to_string()),
                result_sets: Vec::new(),
            }));
        }
    }
    let mut lease = opened.lease;
    if let Some(database) = &request.database {
        use_database(&mut lease, database, state.config.query_max_runtime)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
    }
    if state.queries.has_bulk(&session_id) {
        return Ok(Json(SequentialScriptResult {
            ok: false,
            execution_id: request.execution_id,
            statement_count: statements.len(),
            statements_executed: 0,
            exec_time_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
            failed_statement_index: None,
            error: Some("A script is already running for this session.".to_string()),
            result_sets: Vec::new(),
        }));
    }
    let (active, key) = state
        .queries
        .begin(
            &session_id,
            Some(&request.execution_id),
            identity.username.as_deref().unwrap_or("local"),
            request.database.clone(),
            request.tab_id.clone(),
            &request.sql,
            "bulk",
        )
        .map_err(|_| ApiError::conflict("Query execution ID is already active"))?;
    let guard = ScriptGuard {
        registry: state.queries.clone(),
        key: Some(key),
    };
    if active.set_thread(lease.thread_id()) {
        // Already cancelled; return a normal failure below.
    }
    let deadline = started + state.config.bulk_max_runtime;
    let limit = request
        .limit
        .map(|value| value as u64)
        .unwrap_or(opened.session.query_limit)
        .min(state.config.query_max_result_rows);
    let mut results = Vec::new();
    let mut executed = 0usize;
    let mut failed_index = None;
    let mut error_message = None;
    let mut timed_out = false;
    for (index, statement) in statements.iter().enumerate() {
        if Instant::now() > deadline || active.is_cancelled() {
            failed_index = Some(index);
            timed_out = !active.is_cancelled();
            error_message = Some(if active.is_cancelled() {
                "Script cancelled".to_string()
            } else {
                format!(
                    "Script exceeded the {}-second execution limit",
                    state.config.bulk_max_runtime.as_secs_f64()
                )
            });
            break;
        }
        let sql = crate::sql::add_row_limit(statement, limit).unwrap_or_else(|| statement.clone());
        let statement_started = Instant::now();
        let remaining = deadline.saturating_duration_since(Instant::now());
        let result_sets = run_query_sets(
            &mut lease,
            &sql,
            state.config.query_max_result_rows,
            remaining,
        )
        .await;
        match result_sets {
            Ok(outcomes) => {
                executed += 1;
                if outcomes.is_empty() {
                    results.push(SequentialScriptResultSet {
                        statement_index: index,
                        result_set_index: 0,
                        sql: statement.clone(),
                        result: QueryResult {
                            columns: Vec::new(),
                            rows: Vec::new(),
                            row_count: 0,
                            exec_time_ms: round2(
                                statement_started.elapsed().as_secs_f64() * 1000.0,
                            ),
                            error: None,
                            affected_rows: None,
                            insert_id: None,
                            truncated: false,
                            execution_id: Some(format!("{}-{index}-0", request.execution_id)),
                            timings: None,
                        },
                    });
                }
                for (result_set_index, outcome) in outcomes.into_iter().enumerate() {
                    let row_count = outcome
                        .affected_rows
                        .map(|value| value.max(0) as usize)
                        .unwrap_or(outcome.rows.len());
                    results.push(SequentialScriptResultSet {
                        statement_index: index,
                        result_set_index,
                        sql: statement.clone(),
                        result: QueryResult {
                            columns: outcome.columns,
                            rows: outcome.rows,
                            row_count,
                            exec_time_ms: round2(
                                statement_started.elapsed().as_secs_f64() * 1000.0,
                            ),
                            error: None,
                            affected_rows: outcome.affected_rows,
                            insert_id: outcome.insert_id,
                            truncated: outcome.truncated,
                            execution_id: Some(format!(
                                "{}-{index}-{result_set_index}",
                                request.execution_id
                            )),
                            timings: None,
                        },
                    });
                }
            }
            Err(error) => {
                failed_index = Some(index);
                timed_out = matches!(error, ExecFailure::Timeout);
                error_message = Some(format!(
                    "{}. Earlier statement effects may already be committed.",
                    error
                ));
                results.push(SequentialScriptResultSet {
                    statement_index: index,
                    result_set_index: 0,
                    sql: statement.clone(),
                    result: QueryResult {
                        columns: Vec::new(),
                        rows: Vec::new(),
                        row_count: 0,
                        exec_time_ms: round2(statement_started.elapsed().as_secs_f64() * 1000.0),
                        error: error_message.clone(),
                        affected_rows: None,
                        insert_id: None,
                        truncated: false,
                        execution_id: None,
                        timings: None,
                    },
                });
                break;
            }
        }
    }
    if !timed_out
        && error_message.is_none()
        && let Some(packet) = lease.conn().last_ok_packet()
    {
        let flags = packet.status_flags();
        if flags.contains(mysql_async::consts::StatusFlags::SERVER_STATUS_IN_TRANS)
            || !flags.contains(mysql_async::consts::StatusFlags::SERVER_STATUS_AUTOCOMMIT)
        {
            error_message = Some(
                "The script ended with a transaction open or autocommit off, so its uncommitted statements were rolled back. Add COMMIT or leave autocommit on."
                    .to_string(),
            );
        }
    }
    if timed_out {
        let _ = state
            .pools
            .kill_thread(&session_id, lease.thread_id())
            .await;
        lease.disconnect().await;
    }
    drop(guard);
    Ok(Json(SequentialScriptResult {
        ok: error_message.is_none(),
        execution_id: request.execution_id,
        statement_count: statements.len(),
        statements_executed: executed,
        exec_time_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
        failed_statement_index: failed_index,
        error: error_message,
        result_sets: results,
    }))
}

pub async fn kill_script(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, execution_id)): Path<(String, String)>,
) -> Result<Json<QueryKillResult>, ApiError> {
    if state
        .store
        .get_session(&session_id, identity.username.as_deref())
        .await?
        .is_none()
    {
        return Err(ApiError::not_found("Session not found"));
    }
    if !state.queries.has_execution(&session_id, &execution_id) {
        return Ok(Json(QueryKillResult {
            ok: false,
            error: Some("No active large write script".to_string()),
        }));
    }
    Ok(Json(
        state
            .queries
            .cancel_execution(
                &state.pools,
                &session_id,
                &execution_id,
                identity.username.as_deref(),
            )
            .await,
    ))
}

struct ScriptGuard {
    registry: Arc<crate::query_registry::QueryRegistry>,
    key: Option<String>,
}

impl Drop for ScriptGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.registry.finish(&key);
        }
    }
}

fn statements_from_request(
    request: &ScriptQueryRequest,
    state: &AppState,
) -> Result<(Option<Vec<String>>, Option<ScriptQueryError>), ApiError> {
    let has_sql = request
        .sql
        .as_deref()
        .is_some_and(|sql| !sql.trim().is_empty());
    let has_statements = request
        .statements
        .as_ref()
        .is_some_and(|items| !items.is_empty());
    if has_sql == has_statements {
        return Ok((
            None,
            Some(script_error(
                "INVALID_REQUEST",
                "Provide exactly one script input.",
                "The request must include either sql or statements.",
                "Send pasted SQL in the sql field.",
            )),
        ));
    }
    if let Some(sql) = &request.sql {
        if sql.len() > state.config.bulk_max_body_bytes {
            return Ok((
                None,
                Some(script_error(
                    "BODY_TOO_LARGE",
                    "Large write script is too large.",
                    "The submitted SQL body exceeds the server byte limit.",
                    "Split the script into smaller batches.",
                )),
            ));
        }
        match crate::sql::split::split_sql_script(sql, state.config.bulk_max_statement_bytes) {
            Ok(statements) => Ok((Some(statements), None)),
            Err(error) => Ok((
                None,
                Some(script_error(
                    "PARSE_ERROR",
                    "The SQL script could not be parsed.",
                    &error.to_string(),
                    "Fix the quoted string, comment, delimiter, or statement size and retry.",
                )),
            )),
        }
    } else {
        let statements: Vec<String> = request
            .statements
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|statement| statement.trim().to_string())
            .filter(|statement| !statement.is_empty())
            .collect();
        Ok((Some(statements), None))
    }
}

fn validate_statements(statements: &[String], state: &AppState) -> ScriptQueryValidationResult {
    if statements.is_empty() {
        return ScriptQueryValidationResult {
            ok: false,
            statement_count: 0,
            operation_counts: BTreeMap::new(),
            rejected_statement_index: None,
            rejected_statement_preview: None,
            error: Some(script_error(
                "EMPTY_SCRIPT",
                "No SQL statements were found.",
                "The submitted script is empty.",
                "Add INSERT, UPDATE, or DELETE statements.",
            )),
        };
    }
    if statements.len() > state.config.bulk_max_statements {
        return ScriptQueryValidationResult {
            ok: false,
            statement_count: statements.len(),
            operation_counts: BTreeMap::new(),
            rejected_statement_index: None,
            rejected_statement_preview: None,
            error: Some(script_error(
                "TOO_MANY_STATEMENTS",
                &format!(
                    "Large write script is over the {} statement limit.",
                    state.config.bulk_max_statements
                ),
                &format!("The script contains {} statements.", statements.len()),
                "Split the script into smaller batches.",
            )),
        };
    }
    let mut counts = BTreeMap::from([
        ("INSERT".to_string(), 0usize),
        ("UPDATE".to_string(), 0usize),
        ("DELETE".to_string(), 0usize),
    ]);
    for (index, statement) in statements.iter().enumerate() {
        if statement.len() > state.config.bulk_max_statement_bytes {
            return rejected(
                statements.len(),
                counts,
                index,
                statement,
                script_error(
                    "STATEMENT_TOO_LARGE",
                    "A statement is too large for large write script execution.",
                    &format!(
                        "Statement {} exceeds the per-statement byte limit.",
                        index + 1
                    ),
                    "Split or shrink this statement.",
                ),
            );
        }
        let unwrapped = crate::sql::unwrap_executable_comments(statement);
        let upper = unwrapped.to_ascii_uppercase();
        let kind = crate::sql::statement_kind(&unwrapped).unwrap_or_default();
        if !WRITE_KINDS.contains(&kind.as_str()) {
            return rejected(
                statements.len(),
                counts,
                index,
                statement,
                script_error(
                    "UNSUPPORTED_STATEMENT",
                    "Large write scripts only accept INSERT, UPDATE, and DELETE.",
                    &format!(
                        "Statement {} starts with {}.",
                        index + 1,
                        if kind.is_empty() {
                            "unknown SQL"
                        } else {
                            &kind
                        }
                    ),
                    "Run mixed scripts with the normal query path or remove unsupported statements.",
                ),
            );
        }
        let keywords = crate::sql::top_level_keywords(&unwrapped);
        if kind == "INSERT" && !keywords.iter().any(|word| word == "VALUES") {
            return rejected(
                statements.len(),
                counts,
                index,
                statement,
                script_error(
                    "UNSUPPORTED_INSERT",
                    "Large write scripts only accept INSERT ... VALUES.",
                    &format!("Statement {} is not an INSERT ... VALUES form.", index + 1),
                    "Rewrite it as INSERT ... VALUES or run it normally.",
                ),
            );
        }
        if upper.contains("/*!")
            || keywords.iter().any(|word| {
                matches!(
                    word.as_str(),
                    "ON" | "DUPLICATE"
                        | "WITH"
                        | "SELECT"
                        | "CALL"
                        | "USE"
                        | "DROP"
                        | "ALTER"
                        | "CREATE"
                        | "TRUNCATE"
                        | "REPLACE"
                        | "LOAD"
                        | "LOCK"
                        | "UNLOCK"
                        | "START"
                        | "BEGIN"
                        | "COMMIT"
                        | "ROLLBACK"
                )
            })
        {
            return rejected(
                statements.len(),
                counts,
                index,
                statement,
                script_error(
                    "UNSUPPORTED_STATEMENT",
                    "This write form is not eligible for large write script execution.",
                    &format!(
                        "Statement {} uses SQL outside the supported write grammar.",
                        index + 1
                    ),
                    "Use simple INSERT VALUES, UPDATE ... WHERE, or DELETE ... WHERE statements.",
                ),
            );
        }
        if crate::sql::target_table(&unwrapped).is_none() {
            return rejected(
                statements.len(),
                counts,
                index,
                statement,
                script_error(
                    "UNSUPPORTED_STATEMENT",
                    "Large write scripts only accept simple single-table writes.",
                    &format!(
                        "Statement {} target table could not be parsed unambiguously.",
                        index + 1
                    ),
                    "Use simple INSERT INTO table, UPDATE table SET, or DELETE FROM table WHERE forms.",
                ),
            );
        }
        if matches!(kind.as_str(), "UPDATE" | "DELETE")
            && !keywords.iter().any(|word| word == "WHERE")
        {
            return rejected(
                statements.len(),
                counts,
                index,
                statement,
                script_error(
                    "MISSING_WHERE",
                    &format!("{kind} statements need WHERE in large write scripts."),
                    &format!("Statement {} has no detectable WHERE clause.", index + 1),
                    "Add a WHERE clause or run the statement manually.",
                ),
            );
        }
        if let Some(count) = counts.get_mut(&kind) {
            *count += 1;
        }
    }
    ScriptQueryValidationResult {
        ok: true,
        statement_count: statements.len(),
        operation_counts: counts,
        rejected_statement_index: None,
        rejected_statement_preview: None,
        error: None,
    }
}

fn rejected(
    statement_count: usize,
    counts: BTreeMap<String, usize>,
    index: usize,
    statement: &str,
    error: ScriptQueryError,
) -> ScriptQueryValidationResult {
    ScriptQueryValidationResult {
        ok: false,
        statement_count,
        operation_counts: counts,
        rejected_statement_index: Some(index),
        rejected_statement_preview: Some(preview_statement(statement)),
        error: Some(error),
    }
}

fn script_scope_error(
    statements: &[String],
    scope: Option<std::collections::HashSet<String>>,
    current_database: Option<&str>,
) -> Option<(usize, String, ScriptQueryError)> {
    let scope = scope?;
    for (index, statement) in statements.iter().enumerate() {
        let Some((database, _)) = crate::sql::target_table(statement) else {
            continue;
        };
        let resolved = database.or_else(|| current_database.map(str::to_string));
        if let Some(resolved) = resolved
            && !scope.contains(&resolved)
        {
            return Some((
                index,
                preview_statement(statement),
                script_error(
                    "OUT_OF_SCOPE_DATABASE",
                    "Large write script targets a database this connection cannot use.",
                    &format!(
                        "Statement {} targets {resolved}, which is outside this connection's allowed databases.",
                        index + 1
                    ),
                    "Remove the statement, or ask an administrator to extend this connection's allowed databases.",
                ),
            ));
        }
    }
    None
}

async fn check_transactional_targets(
    state: &Arc<AppState>,
    lease: &mut Lease,
    statements: &[String],
    current_database: Option<&str>,
) -> Result<Option<(usize, String, ScriptQueryError)>, ApiError> {
    let mut seen: std::collections::HashMap<(String, String), String> =
        std::collections::HashMap::new();
    for (index, statement) in statements.iter().enumerate() {
        let Some((database, table)) = crate::sql::target_table(statement) else {
            continue;
        };
        let database = database
            .or_else(|| current_database.map(str::to_string))
            .unwrap_or_default();
        if database.is_empty() {
            return Ok(Some((
                index,
                preview_statement(statement),
                script_error(
                    "NO_DATABASE_SELECTED",
                    "Large write scripts need a selected database.",
                    "Unqualified table names cannot be checked without a current database.",
                    "Select a database or qualify each table as database.table.",
                ),
            )));
        }
        let key = (database.clone(), table.clone());
        let engine = if let Some(engine) = seen.get(&key) {
            engine.clone()
        } else {
            let sql = format!(
                "SELECT ENGINE FROM information_schema.TABLES WHERE TABLE_SCHEMA={} AND TABLE_NAME={}",
                crate::db::util::escape_json_value(&Value::String(database.clone()))
                    .unwrap_or_else(|_| "''".into()),
                crate::db::util::escape_json_value(&Value::String(table.clone()))
                    .unwrap_or_else(|_| "''".into())
            );
            let outcome = run_query(
                lease,
                &sql,
                state.config.query_max_result_rows,
                state.config.query_max_runtime,
            )
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
            let engine = outcome
                .rows
                .first()
                .and_then(|row| row.first())
                .and_then(Value::as_str)
                .map(str::to_uppercase)
                .unwrap_or_default();
            seen.insert(key.clone(), engine.clone());
            engine
        };
        if NONTRANSACTIONAL_ENGINES.contains(&engine.as_str()) {
            return Ok(Some((
                index,
                preview_statement(statement),
                script_error(
                    "NONTRANSACTIONAL_TABLE",
                    "Large write scripts cannot guarantee rollback for this table.",
                    &format!(
                        "Statement {} targets {database}.{table}, which uses the non-transactional {} engine.",
                        index + 1,
                        engine.to_lowercase()
                    ),
                    "Convert the table to InnoDB or run this script manually after accepting that rollback is not guaranteed.",
                ),
            )));
        }
    }
    Ok(None)
}

async fn use_database(lease: &mut Lease, database: &str, timeout: Duration) -> Result<(), String> {
    let quoted = quote_ident(database).map_err(|error| error.to_string())?;
    match run_statement(lease, &format!("USE {quoted}"), timeout).await {
        Ok(_) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn script_failure(
    execution_id: &str,
    statements_executed: usize,
    affected_rows: i64,
    started: Instant,
    failed_index: Option<usize>,
    failed_preview: Option<String>,
    rolled_back: bool,
    error: ScriptQueryError,
) -> ScriptQueryResult {
    ScriptQueryResult {
        ok: false,
        execution_id: execution_id.to_string(),
        statements_executed,
        affected_rows,
        exec_time_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
        failed_statement_index: failed_index,
        failed_statement_preview: failed_preview,
        rolled_back,
        error: Some(error),
    }
}

fn script_error(code: &str, problem: &str, cause: &str, fix: &str) -> ScriptQueryError {
    ScriptQueryError {
        code: code.to_string(),
        problem: problem.to_string(),
        cause: cause.to_string(),
        fix: fix.to_string(),
        docs_url: format!(
            "/docs/bulk-execution#{}",
            code.to_lowercase().replace('_', "-")
        ),
    }
}

fn preview_statement(statement: &str) -> String {
    statement
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect()
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

// Keep the unused timing model imported for the sequential result shape.
#[allow(dead_code)]
fn _timings() -> QueryTimings {
    QueryTimings::default()
}

#[allow(dead_code)]
fn _validation() -> ApiError {
    validation_error("field", "invalid")
}

// Keep the scope-fail-closed lists named for future statement classification.
#[allow(dead_code)]
fn _scope_kinds() -> (&'static [&'static str], &'static [&'static str]) {
    (&SCOPE_FAIL_CLOSED_KINDS, &SCOPE_TARGETLESS_OK)
}
