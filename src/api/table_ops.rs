//! Table and index management endpoints.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Extension, Path, RawQuery, State};
use axum::http::StatusCode;

use crate::auth::Identity;
use crate::db::util::{
    ValueError, escape_string_literal, format_default_clause, validate_charset, validate_col_type,
    validate_collation, validate_engine, validate_index_type,
};
use crate::error::ApiError;
use crate::models::{
    AddColumnRequest, AnalyzeTableResult, CreateIndexRequest, CreateTableRequest,
    ModifyColumnRequest, SetPrimaryKeyRequest, TableDdlResult, TableOperationResult,
};
use crate::state::AppState;

use super::common::{cell_i64, open_session, quote_ident, rows, statement};
use super::validation_error;

const ANALYZE_THROTTLE: Duration = Duration::from_secs(600);
const ANALYZE_SIZE_LIMIT: i64 = 1 << 30;

pub fn invalidate_analyze_cache(state: &AppState, session_id: &str) {
    state
        .analyze_cache
        .lock()
        .retain(|(session, _, _), _| session != session_id);
}

pub async fn create_table(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database)): Path<(String, String)>,
    Json(request): Json<CreateTableRequest>,
) -> Result<(StatusCode, Json<TableDdlResult>), ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    if request.columns.is_empty() {
        return Err(validation_error(
            "columns",
            "At least one column definition is required",
        ));
    }
    let mut column_definitions = Vec::new();
    let mut primary_columns = Vec::new();
    for column in &request.columns {
        let name = quote_ident(&column.name)?;
        let column_type = map_value_error(validate_col_type(&column.data_type))?;
        let nullable = if column.nullable { "" } else { " NOT NULL" };
        let auto_increment = if column.auto_increment {
            " AUTO_INCREMENT"
        } else {
            ""
        };
        let default = map_value_error(format_default_clause(column.default.as_deref(), false))?;
        let comment = match &column.comment {
            Some(comment) => format!(
                " COMMENT '{}'",
                map_value_error(escape_string_literal(comment))?
            ),
            None => String::new(),
        };
        column_definitions.push(format!(
            "  {name} {column_type}{nullable}{auto_increment}{default}{comment}"
        ));
        if column.primary_key {
            primary_columns.push(name);
        }
    }
    if !primary_columns.is_empty() {
        column_definitions.push(format!("  PRIMARY KEY ({})", primary_columns.join(", ")));
    }
    let engine = map_value_error(validate_engine(&request.engine))?;
    let charset = map_value_error(validate_charset(&request.charset))?;
    let collation = map_value_error(validate_collation(&request.collation))?;
    let sql = format!(
        "CREATE TABLE {}.{} (\n{}\n) ENGINE={engine} DEFAULT CHARSET={charset} COLLATE={collation}",
        quote_ident(&database)?,
        quote_ident(&request.name)?,
        column_definitions.join(",\n")
    );
    statement(&state, &mut lease, &sql).await?;
    Ok((StatusCode::CREATED, Json(TableDdlResult { ok: true, sql })))
}

async fn simple_table_operation(
    state: &Arc<AppState>,
    session_id: &str,
    acting: Option<&str>,
    database: &str,
    table: &str,
    verb: &str,
) -> Result<Json<TableOperationResult>, ApiError> {
    let opened = open_session(state, session_id, acting, Some(database)).await?;
    let mut lease = opened.lease;
    let sql = format!(
        "{verb} TABLE {}.{}",
        quote_ident(database)?,
        quote_ident(table)?
    );
    statement(state, &mut lease, &sql).await?;
    Ok(Json(TableOperationResult { ok: true }))
}

pub async fn drop_table(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
) -> Result<Json<TableOperationResult>, ApiError> {
    simple_table_operation(
        &state,
        &session_id,
        identity.username.as_deref(),
        &database,
        &table,
        "DROP",
    )
    .await
}

pub async fn analyze_table(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
    RawQuery(raw): RawQuery,
) -> Result<Json<AnalyzeTableResult>, ApiError> {
    let force = parse_force(raw.as_deref());
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let key = (session_id.clone(), database.clone(), table.clone());
    let now = Instant::now();
    let throttled = state
        .analyze_cache
        .lock()
        .get(&key)
        .is_some_and(|last| now.duration_since(*last) < ANALYZE_THROTTLE);
    let analyzed = if !force && throttled {
        false
    } else {
        let stats_sql = format!(
            "SELECT DATA_LENGTH FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
            sql_string(&database),
            sql_string(&table)
        );
        let stats = rows(&state, &mut lease, &stats_sql).await?;
        let data_length = stats
            .first()
            .and_then(|row| row.first())
            .and_then(|value| value.as_i64());
        if !force && data_length.is_some_and(|length| length >= analyze_size_limit()) {
            false
        } else {
            let sql = format!(
                "ANALYZE TABLE {}.{}",
                quote_ident(&database)?,
                quote_ident(&table)?
            );
            rows(&state, &mut lease, &sql).await?;
            state.analyze_cache.lock().insert(key, now);
            true
        }
    };
    let stats_sql = format!(
        "SELECT TABLE_ROWS, DATA_LENGTH FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
        sql_string(&database),
        sql_string(&table)
    );
    let stats = rows(&state, &mut lease, &stats_sql).await?;
    let row = stats.first();
    Ok(Json(AnalyzeTableResult {
        ok: true,
        analyzed,
        row_count: row.and_then(|row| cell_i64(row.first())),
        data_length: row
            .and_then(|row| row.get(1))
            .and_then(|value| value.as_i64()),
    }))
}

pub async fn truncate_table(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
) -> Result<Json<TableOperationResult>, ApiError> {
    simple_table_operation(
        &state,
        &session_id,
        identity.username.as_deref(),
        &database,
        &table,
        "TRUNCATE",
    )
    .await
}

pub async fn create_index(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
    Json(request): Json<CreateIndexRequest>,
) -> Result<(StatusCode, Json<TableDdlResult>), ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let unique = if request.unique { "UNIQUE " } else { "" };
    let columns = request
        .columns
        .iter()
        .map(|column| quote_ident(column))
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    let index_type = map_value_error(validate_index_type(&request.index_type))?;
    let sql = format!(
        "CREATE {unique}INDEX {} ON {}.{} ({columns}) USING {index_type}",
        quote_ident(&request.name)?,
        quote_ident(&database)?,
        quote_ident(&table)?
    );
    statement(&state, &mut lease, &sql).await?;
    Ok((StatusCode::CREATED, Json(TableDdlResult { ok: true, sql })))
}

pub async fn drop_index(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table, index_name)): Path<(String, String, String, String)>,
) -> Result<Json<TableOperationResult>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let sql = format!(
        "DROP INDEX {} ON {}.{}",
        quote_ident(&index_name)?,
        quote_ident(&database)?,
        quote_ident(&table)?
    );
    statement(&state, &mut lease, &sql).await?;
    Ok(Json(TableOperationResult { ok: true }))
}

pub async fn set_primary_key(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
    Json(request): Json<SetPrimaryKeyRequest>,
) -> Result<(StatusCode, Json<TableDdlResult>), ApiError> {
    if request.columns.is_empty() {
        return Err(ApiError::bad_request(
            "At least one column is required for primary key",
        ));
    }
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let columns = request
        .columns
        .iter()
        .map(|column| quote_ident(column))
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    let qualified = format!("{}.{}", quote_ident(&database)?, quote_ident(&table)?);
    let combined = format!("ALTER TABLE {qualified} DROP PRIMARY KEY, ADD PRIMARY KEY ({columns})");
    let add_only = format!("ALTER TABLE {qualified} ADD PRIMARY KEY ({columns})");
    let sql =
        match crate::db::exec::run_statement(&mut lease, &combined, state.config.query_max_runtime)
            .await
        {
            Ok(_) => combined,
            Err(crate::db::exec::ExecFailure::Mysql(message))
                if message.contains("1091")
                    || message.to_lowercase().contains("can't drop 'primary'") =>
            {
                statement(&state, &mut lease, &add_only).await?;
                add_only
            }
            Err(error) => return Err(super::common::exec_error(error)),
        };
    Ok((StatusCode::CREATED, Json(TableDdlResult { ok: true, sql })))
}

pub async fn drop_primary_key(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
) -> Result<Json<TableDdlResult>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let sql = format!(
        "ALTER TABLE {}.{} DROP PRIMARY KEY",
        quote_ident(&database)?,
        quote_ident(&table)?
    );
    statement(&state, &mut lease, &sql).await?;
    Ok(Json(TableDdlResult { ok: true, sql }))
}

pub async fn add_column(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
    Json(request): Json<AddColumnRequest>,
) -> Result<(StatusCode, Json<TableDdlResult>), ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let column_type = map_value_error(validate_col_type(&request.data_type))?;
    let nullable = if request.nullable { "" } else { " NOT NULL" };
    let default = map_value_error(format_default_clause(
        request.default.as_deref(),
        request.default_is_literal,
    ))?;
    let comment = match &request.comment {
        Some(comment) => format!(
            " COMMENT '{}'",
            map_value_error(escape_string_literal(comment))?
        ),
        None => String::new(),
    };
    let sql = format!(
        "ALTER TABLE {}.{} ADD COLUMN {} {column_type}{nullable}{default}{comment}",
        quote_ident(&database)?,
        quote_ident(&table)?,
        quote_ident(&request.name)?
    );
    statement(&state, &mut lease, &sql).await?;
    Ok((StatusCode::CREATED, Json(TableDdlResult { ok: true, sql })))
}

pub async fn modify_column(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table, column)): Path<(String, String, String, String)>,
    Json(request): Json<ModifyColumnRequest>,
) -> Result<Json<TableDdlResult>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let new_name = request.name.clone().unwrap_or_else(|| column.clone());
    let column_type = map_value_error(validate_col_type(&request.data_type))?;
    let nullable = match request.nullable {
        Some(true) => " NULL",
        Some(false) => " NOT NULL",
        None => "",
    };
    let default = map_value_error(format_default_clause(
        request.default.as_deref(),
        request.default_is_literal,
    ))?;
    let comment = match &request.comment {
        Some(comment) => format!(
            " COMMENT '{}'",
            map_value_error(escape_string_literal(comment))?
        ),
        None => String::new(),
    };
    let action = if request.name.as_deref().is_some_and(|name| name != column) {
        format!(
            "CHANGE COLUMN {} {} {column_type}{nullable}{default}{comment}",
            quote_ident(&column)?,
            quote_ident(&new_name)?
        )
    } else {
        format!(
            "MODIFY COLUMN {} {column_type}{nullable}{default}{comment}",
            quote_ident(&column)?
        )
    };
    let sql = format!(
        "ALTER TABLE {}.{} {action}",
        quote_ident(&database)?,
        quote_ident(&table)?
    );
    statement(&state, &mut lease, &sql).await?;
    Ok(Json(TableDdlResult { ok: true, sql }))
}

pub async fn drop_column(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table, column)): Path<(String, String, String, String)>,
) -> Result<Json<TableOperationResult>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let sql = format!(
        "ALTER TABLE {}.{} DROP COLUMN {}",
        quote_ident(&database)?,
        quote_ident(&table)?,
        quote_ident(&column)?
    );
    statement(&state, &mut lease, &sql).await?;
    Ok(Json(TableOperationResult { ok: true }))
}

fn map_value_error(result: Result<String, ValueError>) -> Result<String, ApiError> {
    result.map_err(|error| ApiError::bad_request(error.to_string()))
}

fn sql_string(value: &str) -> String {
    crate::db::util::escape_json_string(value)
}

fn parse_force(raw: Option<&str>) -> bool {
    raw.and_then(|raw| {
        url::form_urlencoded::parse(raw.as_bytes())
            .find(|(key, _)| key == "force")
            .map(|(_, value)| matches!(value.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
    })
    .unwrap_or(false)
}

fn analyze_size_limit() -> i64 {
    #[cfg(feature = "test-faults")]
    if let Ok(value) = std::env::var("LAGUN_TEST_ANALYZE_SIZE_LIMIT")
        && let Ok(value) = value.parse::<i64>()
    {
        return value;
    }
    ANALYZE_SIZE_LIMIT
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn parse_force_accepts_common_truthy_values() {
        assert!(!parse_force(None));
        assert!(!parse_force(Some("")));
        assert!(!parse_force(Some("force=0")));
        assert!(!parse_force(Some("other=true")));
        for value in ["1", "true", "TRUE", "yes", "on", "On"] {
            assert!(parse_force(Some(&format!("force={value}"))), "{value}");
        }
    }

    #[test]
    fn value_errors_map_to_bad_requests_and_sql_is_quoted() {
        let error = map_value_error(Err(ValueError::new("bad type"))).unwrap_err();
        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(error.to_string(), "bad type");
        assert_eq!(map_value_error(Ok("INT".into())).unwrap(), "INT");
        assert_eq!(sql_string("O'Brien"), "'O''Brien'");
    }
}
