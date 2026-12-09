//! Query execution and cancellation.

use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::extract::{Extension, Path, State};

use crate::auth::Identity;
use crate::db::exec::{ExecFailure, elapsed_ms, run_query, set_database};
use crate::error::ApiError;
use crate::middleware::round2;
use crate::models::{QueryKillResult, QueryRequest, QueryResult, QueryTimings};
use crate::state::{AppState, effective_scope, require_db_scope};

use super::validation_error;

const CONNECTION_RESET_ERROR: &str = "Lagun reset the shared connection because this statement left a transaction open or autocommit off, so the change cannot be committed from this tab. Run the transaction and its writes as one script.";

struct FinishGuard {
    registry: Arc<crate::query_registry::QueryRegistry>,
    key: String,
}

#[cfg(feature = "test-faults")]
async fn test_pause(variable: &str) {
    if let Ok(millis) = std::env::var(variable)
        && let Ok(millis) = millis.parse::<u64>()
    {
        tokio::time::sleep(std::time::Duration::from_millis(millis)).await;
    }
}

#[cfg(not(feature = "test-faults"))]
async fn test_pause(_variable: &str) {}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.registry.finish(&self.key);
    }
}

pub async fn execute_query(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(request): Json<QueryRequest>,
) -> Result<Json<QueryResult>, ApiError> {
    validate_request(&request, state.config.query_max_result_rows)?;
    let session = state
        .store
        .get_session(&session_id, identity.username.as_deref())
        .await?
        .ok_or_else(|| ApiError::not_found("Session not found"))?;
    let effective_db = request
        .database
        .clone()
        .or_else(|| session.default_db.clone())
        .filter(|database| !database.is_empty());
    if let Some(database) = &request.database {
        require_db_scope(&session, Some(database))?;
    }
    let stripped = request.sql.trim().trim_end_matches(';').trim().to_string();
    enforce_statement_scope(&session, &stripped, effective_db.as_deref())?;
    if stripped.is_empty() {
        return Ok(Json(query_error(
            "(1065, \"Query was empty\")",
            &request,
            QueryTimings::default(),
        )));
    }
    let statements =
        match crate::sql::split::split_sql_script(&stripped, state.config.bulk_max_body_bytes) {
            Ok(statements) => statements,
            Err(error) => {
                return Ok(Json(query_error(
                    &format!("(1064, {:?})", error.0),
                    &request,
                    QueryTimings::default(),
                )));
            }
        };
    if statements.len() > 1 {
        return Ok(Json(query_error(
            "(1064, \"Multiple statements are not allowed in one query. Use the script editor.\")",
            &request,
            QueryTimings::default(),
        )));
    }
    let limit = request
        .limit
        .map(|value| value as u64)
        .unwrap_or(session.query_limit)
        .min(state.config.query_max_result_rows);
    let sql = crate::sql::add_row_limit(&stripped, limit).unwrap_or_else(|| stripped.clone());

    let (active, key) = state
        .queries
        .begin(
            &session_id,
            request.execution_id.as_deref(),
            identity.username.as_deref().unwrap_or("local"),
            effective_db.clone(),
            request.tab_id.clone(),
            &stripped,
            "query",
        )
        .map_err(|_| ApiError::conflict("Query execution ID is already active"))?;
    let _guard = FinishGuard {
        registry: state.queries.clone(),
        key,
    };
    let started = Instant::now();
    let pool_wait_started = Instant::now();
    let acquire = state
        .pools
        .acquire(&session_id, identity.username.as_deref());
    tokio::pin!(acquire);
    let mut lease = tokio::select! {
        biased;
        _ = active.wait_cancelled() => {
            return Ok(Json(query_error(
                "Query cancelled",
                &request,
                QueryTimings {
                    pool_wait_ms: elapsed_ms(pool_wait_started),
                    total_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
                    ..QueryTimings::default()
                },
            )));
        }
        result = &mut acquire => match result {
            Ok(lease) => lease,
            Err(error) => return Err(error.into()),
        },
    };
    let pool_wait_ms = elapsed_ms(pool_wait_started);
    test_pause("LAGUN_TEST_QUERY_ACQUIRE_DELAY_MS").await;
    active.set_thread(lease.thread_id());
    if active.is_cancelled() {
        return Ok(Json(query_error(
            "Query cancelled",
            &request,
            QueryTimings {
                pool_wait_ms,
                total_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
                ..QueryTimings::default()
            },
        )));
    }

    let setup_started = Instant::now();
    let default_db = session
        .default_db
        .clone()
        .filter(|database| !database.is_empty());
    if let Some(database) = effective_db.as_deref()
        && Some(database) != default_db.as_deref()
        && let Err(error) = set_database(&mut lease, database).await
    {
        return Ok(Json(
            exec_failure_result(
                &error,
                &request,
                pool_wait_ms,
                elapsed_ms(setup_started),
                &state,
                &session_id,
                lease,
                started,
            )
            .await,
        ));
    }
    let setup_ms = elapsed_ms(setup_started);

    let outcome = run_query(
        &mut lease,
        &sql,
        state.config.query_max_result_rows,
        state.config.query_max_runtime,
    )
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            let error = if active.is_cancelled() {
                ExecFailure::Cancelled
            } else {
                error
            };
            return Ok(Json(
                exec_failure_result(
                    &error,
                    &request,
                    pool_wait_ms,
                    setup_ms,
                    &state,
                    &session_id,
                    lease,
                    started,
                )
                .await,
            ));
        }
    };
    test_pause("LAGUN_TEST_QUERY_EXECUTE_DELAY_MS").await;
    if active.is_cancelled() {
        return Ok(Json(query_error(
            "Query cancelled",
            &request,
            QueryTimings {
                pool_wait_ms,
                setup_ms,
                execute_ms: outcome.execute_ms,
                fetch_ms: outcome.fetch_ms,
                value_serialize_ms: outcome.value_serialize_ms,
                total_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
                metadata_ms: None,
            },
        )));
    }
    let total_ms = round2(started.elapsed().as_secs_f64() * 1000.0);
    let timings = QueryTimings {
        pool_wait_ms,
        setup_ms,
        execute_ms: outcome.execute_ms,
        fetch_ms: outcome.fetch_ms,
        value_serialize_ms: outcome.value_serialize_ms,
        total_ms,
        metadata_ms: None,
    };
    if transaction_left_open(&mut lease, &sql) {
        return Ok(Json(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            exec_time_ms: total_ms,
            error: Some(CONNECTION_RESET_ERROR.to_string()),
            affected_rows: None,
            insert_id: None,
            truncated: false,
            execution_id: request.execution_id,
            timings: Some(timings),
        }));
    }
    let row_count = outcome
        .affected_rows
        .map(|value| value.max(0) as usize)
        .unwrap_or(outcome.rows.len());
    Ok(Json(QueryResult {
        columns: outcome.columns,
        rows: outcome.rows,
        row_count,
        exec_time_ms: total_ms,
        error: None,
        affected_rows: outcome.affected_rows,
        insert_id: outcome.insert_id,
        truncated: outcome.truncated,
        execution_id: request.execution_id,
        timings: Some(timings),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn exec_failure_result(
    error: &ExecFailure,
    request: &QueryRequest,
    pool_wait_ms: f64,
    setup_ms: f64,
    state: &AppState,
    session_id: &str,
    lease: crate::db::pool::Lease,
    started: Instant,
) -> QueryResult {
    let message = match error {
        ExecFailure::Timeout => {
            let _ = state.pools.kill_thread(session_id, lease.thread_id()).await;
            lease.disconnect().await;
            format!(
                "Query exceeded the {}-second execution limit",
                format_g(state.config.query_max_runtime.as_secs_f64())
            )
        }
        ExecFailure::Cancelled => {
            let _ = state.pools.kill_thread(session_id, lease.thread_id()).await;
            lease.disconnect().await;
            "Query cancelled".to_string()
        }
        ExecFailure::Mysql(message) => message.clone(),
    };
    let total_ms = round2(started.elapsed().as_secs_f64() * 1000.0);
    QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
        row_count: 0,
        exec_time_ms: total_ms,
        error: Some(message),
        affected_rows: None,
        insert_id: None,
        truncated: false,
        execution_id: request.execution_id.clone(),
        timings: Some(QueryTimings {
            pool_wait_ms,
            setup_ms,
            total_ms,
            ..QueryTimings::default()
        }),
    }
}

fn query_error(message: &str, request: &QueryRequest, timings: QueryTimings) -> QueryResult {
    QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
        row_count: 0,
        exec_time_ms: timings.total_ms,
        error: Some(message.to_string()),
        affected_rows: None,
        insert_id: None,
        truncated: false,
        execution_id: request.execution_id.clone(),
        timings: Some(timings),
    }
}

pub async fn kill_session_queries(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
) -> Result<Json<QueryKillResult>, ApiError> {
    if state
        .store
        .get_session(&session_id, identity.username.as_deref())
        .await?
        .is_none()
    {
        return Err(ApiError::not_found("Session not found"));
    }
    if !state.queries.has_session(&session_id) {
        return Ok(Json(QueryKillResult {
            ok: false,
            error: Some("No active query".to_string()),
        }));
    }
    let result = state
        .queries
        .cancel_session(&state.pools, &session_id, identity.username.as_deref())
        .await;
    Ok(Json(result))
}

pub async fn kill_query(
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
    let result = state
        .queries
        .cancel_execution(
            &state.pools,
            &session_id,
            &execution_id,
            identity.username.as_deref(),
        )
        .await;
    Ok(Json(result))
}

fn enforce_statement_scope(
    session: &crate::models::SessionRead,
    sql: &str,
    current_database: Option<&str>,
) -> Result<(), ApiError> {
    let Some(scope) = effective_scope(session) else {
        return Ok(());
    };
    for schema in crate::sql::referenced_schemas(sql) {
        if crate::sql::is_exempt_schema(&schema) {
            continue;
        }
        if !scope.contains(&schema) {
            return Err(ApiError::forbidden(format!(
                "Database '{schema}' is not in this connection's allowed databases."
            )));
        }
    }
    let kind = crate::sql::statement_kind(sql).unwrap_or_default();
    let write_like = matches!(
        kind.as_str(),
        "INSERT"
            | "UPDATE"
            | "DELETE"
            | "REPLACE"
            | "MERGE"
            | "CREATE"
            | "DROP"
            | "ALTER"
            | "TRUNCATE"
            | "RENAME"
            | "LOAD"
            | "LOCK"
            | "CALL"
            | "PREPARE"
            | "EXECUTE"
            | "DEALLOCATE"
            | "GRANT"
            | "REVOKE"
    ) || (kind == "WITH"
        && crate::sql::top_level_keywords(sql)
            .iter()
            .skip(1)
            .any(|word| {
                matches!(
                    word.as_str(),
                    "INSERT"
                        | "UPDATE"
                        | "DELETE"
                        | "REPLACE"
                        | "MERGE"
                        | "CREATE"
                        | "DROP"
                        | "ALTER"
                        | "TRUNCATE"
                        | "RENAME"
                        | "LOAD"
                        | "LOCK"
                        | "CALL"
                        | "PREPARE"
                        | "EXECUTE"
                        | "DEALLOCATE"
                        | "GRANT"
                        | "REVOKE"
                )
            }));
    if !write_like {
        return Ok(());
    }
    let target = crate::sql::target_table(sql);
    if target.is_none() && crate::sql::target_database(sql).is_none() {
        if matches!(
            kind.as_str(),
            "INSERT"
                | "UPDATE"
                | "DELETE"
                | "REPLACE"
                | "CREATE"
                | "DROP"
                | "ALTER"
                | "TRUNCATE"
                | "RENAME"
                | "LOAD"
                | "LOCK"
        ) {
            return Ok(());
        }
        return Err(ApiError::forbidden(
            "Statement target cannot be verified against this connection's allowed databases.",
        ));
    }
    if let Some((None, _)) = target
        && current_database.is_none_or(str::is_empty)
    {
        return Err(ApiError::forbidden(
            "Unqualified write needs a selected database in scope.",
        ));
    }
    Ok(())
}

fn validate_request(request: &QueryRequest, max_rows: u64) -> Result<(), ApiError> {
    if let Some(execution_id) = &request.execution_id {
        if execution_id.is_empty() || execution_id.len() > 128 {
            return Err(validation_error(
                "execution_id",
                "String should have between 1 and 128 characters",
            ));
        }
        if !execution_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._:-".contains(character))
        {
            return Err(validation_error(
                "execution_id",
                "String should match pattern '^[A-Za-z0-9._:-]+$'",
            ));
        }
    }
    if let Some(tab_id) = &request.tab_id
        && (tab_id.is_empty() || tab_id.len() > 128)
    {
        return Err(validation_error(
            "tab_id",
            "String should have between 1 and 128 characters",
        ));
    }
    if let Some(limit) = request.limit
        && (limit < 1 || limit as u64 > max_rows)
    {
        return Err(validation_error(
            "limit",
            &format!("Input should be between 1 and {max_rows}"),
        ));
    }
    Ok(())
}

fn transaction_left_open(lease: &mut crate::db::pool::Lease, sql: &str) -> bool {
    leaves_transaction_open_for(
        lease
            .conn()
            .last_ok_packet()
            .map(|packet| packet.status_flags()),
        sql,
    )
}

fn leaves_transaction_open_for(flags: Option<mysql_async::consts::StatusFlags>, sql: &str) -> bool {
    flags.map_or_else(
        || leaves_transaction_open(sql),
        |flags| {
            flags.contains(mysql_async::consts::StatusFlags::SERVER_STATUS_IN_TRANS)
                || !flags.contains(mysql_async::consts::StatusFlags::SERVER_STATUS_AUTOCOMMIT)
        },
    )
}

fn leaves_transaction_open(sql: &str) -> bool {
    let keywords = crate::sql::top_level_keywords(sql);
    let Some(first) = keywords.first() else {
        return false;
    };
    if first == "BEGIN" {
        return true;
    }
    if first == "START" && keywords.get(1).is_some_and(|word| word == "TRANSACTION") {
        return true;
    }
    if first == "SET" {
        let upper = keywords.iter().map(String::as_str).collect::<Vec<_>>();
        if upper.contains(&"GLOBAL") {
            return false;
        }
        if let Some(position) = upper.iter().position(|word| *word == "AUTOCOMMIT") {
            let rest = &upper[position + 1..];
            if rest.contains(&"OFF") {
                return true;
            }
            // The tokenizer keeps `=0` as separate symbols; raw text is simpler
            // for the numeric form, including spaces around the equals sign.
            let compact = sql
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase();
            if compact.contains("autocommit=0") {
                return true;
            }
        }
    }
    false
}

fn format_g(value: f64) -> String {
    format!("{value}")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::models::QueryRequest;

    fn request() -> QueryRequest {
        serde_json::from_value(serde_json::json!({"sql": "SELECT 1"})).expect("query request")
    }

    #[test]
    fn validate_request_covers_execution_tab_and_limit_bounds() {
        let mut query = request();
        assert!(validate_request(&query, 100).is_ok());

        for execution_id in ["", "bad id", "x".repeat(129).as_str()] {
            query.execution_id = Some(execution_id.to_string());
            assert!(validate_request(&query, 100).is_err(), "{execution_id:?}");
        }
        query.execution_id = Some("exec-1.a:b".into());
        assert!(validate_request(&query, 100).is_ok());

        for tab_id in ["", "x".repeat(129).as_str()] {
            query.tab_id = Some(tab_id.to_string());
            assert!(validate_request(&query, 100).is_err(), "{tab_id:?}");
        }
        query.tab_id = Some("tab-1".into());
        assert!(validate_request(&query, 100).is_ok());

        query.limit = Some(0);
        assert!(validate_request(&query, 100).is_err());
        query.limit = Some(101);
        assert!(validate_request(&query, 100).is_err());
        query.limit = Some(100);
        assert!(validate_request(&query, 100).is_ok());
    }

    #[test]
    fn transaction_guess_covers_begin_start_and_autocommit_forms() {
        for sql in [
            "BEGIN",
            "START TRANSACTION",
            "SET autocommit=OFF",
            "SET autocommit = 0",
            "SET SESSION autocommit = 0",
        ] {
            assert!(leaves_transaction_open(sql), "{sql}");
        }
        for sql in [
            "",
            "SELECT 1",
            "COMMIT",
            "SET autocommit=1",
            "SET GLOBAL autocommit=0",
            "START SLAVE",
            "SET @x = 0",
        ] {
            assert!(!leaves_transaction_open(sql), "{sql}");
        }
    }

    #[test]
    fn format_g_trims_only_integral_decimals() {
        assert_eq!(format_g(1.0), "1");
        assert_eq!(format_g(1.5), "1.5");
        assert_eq!(format_g(-0.25), "-0.25");
    }

    #[test]
    fn query_error_preserves_request_fields() {
        let mut request = request();
        request.execution_id = Some("exec".into());
        request.limit = Some(10);
        request.tab_id = Some("tab".into());
        let result = query_error("boom", &request, QueryTimings::default());
        assert_eq!(result.error.as_deref(), Some("boom"));
        assert_eq!(result.execution_id.as_deref(), Some("exec"));
    }
    fn scoped_session(selected: &[&str]) -> crate::models::SessionRead {
        crate::models::SessionRead {
            id: "s".into(),
            name: "s".into(),
            host: "localhost".into(),
            port: 3306,
            username: "dev".into(),
            default_db: Some("app".into()),
            query_limit: 100,
            ssl_enabled: false,
            selected_databases: selected.iter().map(|value| value.to_string()).collect(),
            managed_selected_databases: Vec::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            managed: false,
            is_default: false,
        }
    }

    #[test]
    fn statement_scope_covers_with_writes_and_unqualified_targets() {
        let session = scoped_session(&["app"]);
        assert!(enforce_statement_scope(&session, "SELECT 1", None).is_ok());
        assert!(enforce_statement_scope(&session, "SELECT * FROM app.t", Some("app")).is_ok());
        assert!(enforce_statement_scope(&session, "SELECT * FROM other.t", Some("app")).is_err());
        assert!(
            enforce_statement_scope(
                &session,
                "WITH x AS (SELECT 1) UPDATE app.t SET a=1",
                Some("app")
            )
            .is_ok()
        );
        assert!(
            enforce_statement_scope(
                &session,
                "WITH x AS (SELECT 1) UPDATE other.t SET a=1",
                Some("app")
            )
            .is_err()
        );
        assert!(enforce_statement_scope(&session, "CALL app.proc()", Some("app")).is_err());
        assert!(enforce_statement_scope(&session, "INSERT INTO t VALUES (1)", None).is_err());
        assert!(enforce_statement_scope(&session, "INSERT INTO t VALUES (1)", Some("app")).is_ok());
        assert!(enforce_statement_scope(&session, "INSERT INTO app.t VALUES (1)", None).is_ok());
        assert!(enforce_statement_scope(&session, "DROP DATABASE app", Some("app")).is_ok());
        assert!(enforce_statement_scope(&session, "DROP DATABASE other", Some("app")).is_err());
    }

    #[test]
    fn transaction_flags_and_float_formatting_cover_both_sides() {
        use mysql_async::consts::StatusFlags;

        assert!(leaves_transaction_open_for(
            Some(StatusFlags::SERVER_STATUS_IN_TRANS),
            "SELECT 1"
        ));
        assert!(leaves_transaction_open_for(
            Some(StatusFlags::empty()),
            "SELECT 1"
        ));
        assert!(!leaves_transaction_open_for(
            Some(StatusFlags::SERVER_STATUS_AUTOCOMMIT),
            "SELECT 1"
        ));
        assert!(leaves_transaction_open_for(None, "BEGIN"));
        assert!(!leaves_transaction_open_for(None, "SELECT 1"));
        assert_eq!(format_g(2.0), "2");
        assert_eq!(format_g(2.5), "2.5");
    }
}
