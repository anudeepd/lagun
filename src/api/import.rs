//! CSV and MySQL dump import.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Extension, Multipart, Path, State};
use encoding_rs::Encoding;
use encoding_rs_io::DecodeReaderBytesBuilder;
use serde_json::Value;
use tempfile::NamedTempFile;

use crate::auth::Identity;
use crate::db::exec::{ExecFailure, run_query, run_statement};
use crate::db::pool::Lease;
use crate::error::ApiError;
use crate::models::{ImportConfig, ImportResult, PreviewResult, PreviewStatement};
use crate::state::{AppState, effective_scope, require_db_scope};

use super::validation_error;

const PREVIEW_CELL_CHARS: usize = 500;

pub async fn import_preview(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    multipart: Multipart,
) -> Result<Json<PreviewResult>, ApiError> {
    let session = state
        .store
        .get_session(&session_id, identity.username.as_deref())
        .await?
        .ok_or_else(|| ApiError::not_found("Session not found"))?;
    let (config, staged) = stage_upload(multipart, state.config.import_max_file_bytes).await?;
    require_db_scope(&session, Some(&config.database))?;
    let result = if config.format == "csv" {
        let config_for_preview = config.clone();
        let staged_for_preview = Arc::clone(&staged);
        run_blocking(move || preview_csv(&config_for_preview, &staged_for_preview)).await?
    } else {
        let config_for_preview = config.clone();
        let staged_for_preview = Arc::clone(&staged);
        run_blocking(move || preview_dump(&config_for_preview, &staged_for_preview)).await?
    };
    Ok(Json(result))
}

pub async fn import_data(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    multipart: Multipart,
) -> Result<Json<ImportResult>, ApiError> {
    let session = state
        .store
        .get_session(&session_id, identity.username.as_deref())
        .await?
        .ok_or_else(|| ApiError::not_found("Session not found"))?;
    let (config, staged) = stage_upload(multipart, state.config.import_max_file_bytes).await?;
    require_db_scope(&session, Some(&config.database))?;
    let result = if config.format == "csv" {
        import_csv(
            &state,
            &session_id,
            identity.username.as_deref(),
            &config,
            &staged,
        )
        .await?
    } else {
        import_dump(
            &state,
            &session_id,
            identity.username.as_deref(),
            &config,
            &staged,
            &session,
        )
        .await?
    };
    Ok(Json(result))
}

async fn stage_upload(
    mut multipart: Multipart,
    max_bytes: u64,
) -> Result<(ImportConfig, Arc<NamedTempFile>), ApiError> {
    let mut config_text: Option<String> = None;
    let mut staged: Option<NamedTempFile> = None;
    let mut total = 0u64;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(crate::api::common::bad_request_display)?
    {
        match field.name() {
            Some("config") => {
                let text = field
                    .text()
                    .await
                    .map_err(crate::api::common::bad_request_display)?;
                config_text = Some(text);
            }
            Some("file") => {
                let mut file = run_blocking(NamedTempFile::new)
                    .await
                    .map_err(crate::api::common::internal_display)?;
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(crate::api::common::bad_request_display)?
                {
                    total += chunk.len() as u64;
                    if total > max_bytes {
                        return Err(ApiError::too_large(format!(
                            "File too large ({total} bytes). Max is {max_bytes} bytes."
                        )));
                    }
                    file = run_blocking(move || file.write_all(&chunk).map(|()| file))
                        .await
                        .map_err(crate::api::common::internal_display)?;
                }
                staged = Some(file);
            }
            _ => {}
        }
    }
    let Some(config_text) = config_text else {
        return Err(validation_error("config", "Field required"));
    };
    let Some(staged) = staged else {
        return Err(validation_error("file", "Field required"));
    };
    let mut config: ImportConfig = serde_json::from_str(&config_text).map_err(|error| {
        ApiError::unprocessable(crate::error::Detail::Json(serde_json::json!([{
            "type": "value_error",
            "loc": ["body", "config"],
            "msg": error.to_string(),
            "input": serde_json::Value::Null,
        }])))
    })?;
    let staged = Arc::new(staged);
    config.delimiter = config.delimiter.replace("\\t", "\t");
    validate_config(&config)?;
    Ok((config, staged))
}

fn validate_config(config: &ImportConfig) -> Result<(), ApiError> {
    if !matches!(config.format.as_str(), "csv" | "mysql_dump") {
        return Err(validation_error(
            "format",
            "Input should be 'csv' or 'mysql_dump'",
        ));
    }
    if config.database.trim().is_empty() {
        return Err(validation_error("database", "database must not be empty"));
    }
    if config.format == "csv" && config.table.as_deref().is_none_or(str::is_empty) {
        return Err(validation_error(
            "table",
            "table is required for csv imports",
        ));
    }
    if config.delimiter.is_empty() {
        return Err(validation_error(
            "delimiter",
            "delimiter must be exactly one character",
        ));
    }
    for (field, value) in [
        ("delimiter", &config.delimiter),
        ("quotechar", &config.quotechar),
        ("escapechar", &config.escapechar),
    ] {
        if value.chars().count() > 1 {
            return Err(validation_error(
                field,
                &format!("{field} must be 0 or 1 characters"),
            ));
        }
    }
    if config.format == "csv"
        && !config.quotechar.is_empty()
        && config.delimiter == config.quotechar
    {
        return Err(validation_error(
            "delimiter",
            "delimiter and quotechar must differ",
        ));
    }
    if config.format == "csv"
        && !config.escapechar.is_empty()
        && config.delimiter == config.escapechar
    {
        return Err(validation_error(
            "delimiter",
            "delimiter and escapechar must differ",
        ));
    }
    if !(1..=10_000).contains(&config.batch_size) {
        return Err(validation_error(
            "batch_size",
            "Input should be between 1 and 10000",
        ));
    }
    if !matches!(
        config.strategy.as_str(),
        "insert" | "insert_ignore" | "replace"
    ) {
        return Err(validation_error(
            "strategy",
            "Input should be 'insert', 'insert_ignore' or 'replace'",
        ));
    }
    if Encoding::for_label(config.encoding.as_bytes()).is_none() {
        return Err(ApiError::bad_request(format!(
            "Unknown encoding '{}'",
            config.encoding
        )));
    }
    Ok(())
}

fn open_text_reader(
    staged: &NamedTempFile,
    encoding: &str,
) -> Result<Box<dyn Read + Send>, ApiError> {
    #[cfg(feature = "test-faults")]
    if std::env::var_os("LAGUN_TEST_UNREADABLE_STAGE").is_some() {
        let _ = std::fs::remove_file(staged.path());
    }
    let file = std::fs::File::open(staged.path()).map_err(crate::api::common::internal_display)?;
    let encoding = Encoding::for_label(encoding.as_bytes())
        .ok_or_else(|| ApiError::bad_request(format!("Unknown encoding '{encoding}'")))?;
    let decoder = DecodeReaderBytesBuilder::new()
        .encoding(Some(encoding))
        .bom_sniffing(true)
        .build(file);
    Ok(Box::new(decoder))
}

fn csv_reader(
    staged: &NamedTempFile,
    config: &ImportConfig,
) -> Result<csv::Reader<Box<dyn Read + Send>>, ApiError> {
    let reader = open_text_reader(staged, &config.encoding)?;
    let mut builder = csv::ReaderBuilder::new();
    builder
        .delimiter(config.delimiter.as_bytes()[0])
        .has_headers(false)
        .flexible(true);
    if config.quotechar.is_empty() {
        let escape = config
            .escapechar
            .as_bytes()
            .first()
            .copied()
            .unwrap_or(b'\\');
        builder.quoting(false).escape(Some(escape));
    } else {
        let quote = config.quotechar.as_bytes()[0];
        builder.quote(quote);
        if !config.escapechar.is_empty() && config.escapechar.as_bytes()[0] != quote {
            builder
                .escape(Some(config.escapechar.as_bytes()[0]))
                .double_quote(false);
        }
    }
    Ok(builder.from_reader(reader))
}

fn sample_csv_records(
    mut records: impl Iterator<Item = csv::Result<csv::StringRecord>>,
) -> Result<Vec<Vec<String>>, ApiError> {
    let mut sampled: Vec<Vec<String>> = Vec::new();
    for _ in 0..11 {
        match records.next() {
            Some(Ok(record)) => sampled.push(record.iter().map(str::to_string).collect()),
            Some(Err(error)) => {
                return Err(ApiError::bad_request(format!("CSV parse error: {error}")));
            }
            None => break,
        }
    }
    Ok(sampled)
}

fn preview_csv(config: &ImportConfig, staged: &NamedTempFile) -> Result<PreviewResult, ApiError> {
    let mut reader = csv_reader(staged, config)?;
    let sampled = sample_csv_records(reader.records())?;
    if sampled.is_empty() {
        return Err(ApiError::bad_request("File is empty"));
    }
    let (columns, rows) = if config.first_row_header {
        (sampled[0].clone(), sampled[1..].to_vec())
    } else {
        (
            (1..=sampled[0].len())
                .map(|index| format!("col_{index}"))
                .collect(),
            sampled.clone(),
        )
    };
    let bounded_columns = columns.iter().map(|value| bound_cell(value)).collect();
    let bounded_rows = rows
        .iter()
        .take(10)
        .map(|row| row.iter().map(|value| bound_cell(value)).collect())
        .collect();
    Ok(PreviewResult {
        columns: bounded_columns,
        rows: bounded_rows,
        total_lines_sampled: rows.len(),
        format: "csv".to_string(),
        statements: Vec::new(),
    })
}

fn bound_cell(value: &str) -> String {
    if value.chars().count() <= PREVIEW_CELL_CHARS {
        return value.to_string();
    }
    let truncated: String = value.chars().take(PREVIEW_CELL_CHARS).collect();
    format!("{truncated}…")
}

fn preview_dump(config: &ImportConfig, staged: &NamedTempFile) -> Result<PreviewResult, ApiError> {
    let reader = open_text_reader(staged, &config.encoding)?;
    let mut statements = crate::sql::split::SqlStatementReader::new(reader, 64 * 1024 * 1024);
    let mut preview = Vec::new();
    for _ in 0..10 {
        match statements.next_statement() {
            Ok(Some((statement, line))) => preview.push(PreviewStatement {
                line,
                sql: statement_preview(&statement),
            }),
            Ok(None) => break,
            Err(error) => return Err(ApiError::bad_request(format!("SQL parse error: {error}"))),
        }
    }
    Ok(PreviewResult {
        columns: Vec::new(),
        rows: Vec::new(),
        total_lines_sampled: 0,
        format: "mysql_dump".to_string(),
        statements: preview,
    })
}

async fn import_csv(
    state: &Arc<AppState>,
    session_id: &str,
    acting: Option<&str>,
    config: &ImportConfig,
    staged: &Arc<NamedTempFile>,
) -> Result<ImportResult, ApiError> {
    let staged_for_open = Arc::clone(staged);
    let config_for_open = config.clone();
    let mut reader = run_blocking(move || csv_reader(&staged_for_open, &config_for_open)).await?;
    let deadline = Instant::now() + state.config.import_max_runtime;
    let mut lease = state
        .pools
        .acquire(session_id, acting)
        .await
        .map_err(ApiError::from)?;
    let mut rows_processed = 0i64;
    let mut rows_imported = 0i64;
    let mut warnings: Vec<String> = Vec::new();
    let result = import_csv_inner(
        state,
        &mut lease,
        config,
        &mut reader,
        deadline,
        &mut rows_processed,
        &mut rows_imported,
        &mut warnings,
    )
    .await;
    match result {
        Ok(()) => Ok(ImportResult {
            ok: true,
            rows_processed,
            rows_imported,
            method: "batch_insert".to_string(),
            error: None,
            warnings,
            statements_processed: 0,
            statements_succeeded: 0,
            error_statement: None,
            error_line: None,
            partial: false,
        }),
        Err(ImportFailure::Timeout(message)) => {
            let _ = state.pools.kill_thread(session_id, lease.thread_id()).await;
            lease.disconnect().await;
            Ok(ImportResult {
                ok: false,
                rows_processed,
                rows_imported: 0,
                method: "batch_insert".to_string(),
                error: Some(message),
                warnings,
                statements_processed: 0,
                statements_succeeded: 0,
                error_statement: None,
                error_line: None,
                partial: false,
            })
        }
        Err(ImportFailure::Other(message)) => {
            let _ = run_statement(&mut lease, "ROLLBACK", Duration::from_secs(5)).await;
            let _ = run_statement(&mut lease, "SET autocommit=1", Duration::from_secs(5)).await;
            Ok(ImportResult {
                ok: false,
                rows_processed,
                rows_imported: 0,
                method: "batch_insert".to_string(),
                error: Some(message),
                warnings,
                statements_processed: 0,
                statements_succeeded: 0,
                error_statement: None,
                error_line: None,
                partial: false,
            })
        }
        Err(ImportFailure::Api(error)) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
async fn import_csv_inner(
    state: &Arc<AppState>,
    lease: &mut Lease,
    config: &ImportConfig,
    reader: &mut csv::Reader<Box<dyn Read + Send>>,
    deadline: Instant,
    rows_processed: &mut i64,
    rows_imported: &mut i64,
    warnings: &mut Vec<String>,
) -> Result<(), ImportFailure> {
    let db_q = quote(&config.database)?;
    let table = config.table.as_deref().unwrap_or_default();
    let table_q = quote(table)?;
    let first = blocking(|| read_record(reader))?;
    let Some(first) = first else {
        return Err(ImportFailure::Api(ApiError::bad_request("File is empty")));
    };
    let columns: Vec<String> = if config.first_row_header {
        validate_columns(&first)?;
        first.clone()
    } else {
        let sql = format!(
            "SELECT COLUMN_NAME FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA={} AND TABLE_NAME={} ORDER BY ORDINAL_POSITION",
            literal(&config.database),
            literal(table)
        );
        let outcome = run_query(
            lease,
            &sql,
            state.config.query_max_result_rows,
            state.config.query_max_runtime,
        )
        .await
        .map_err(|error| ImportFailure::Other(error.to_string()))?;
        let names: Vec<String> = outcome
            .rows
            .into_iter()
            .filter_map(|row| row.first().and_then(Value::as_str).map(str::to_string))
            .collect();
        if names.is_empty() {
            return Err(ImportFailure::Api(ApiError::bad_request(format!(
                "Table {}.{} not found or has no columns",
                config.database, table
            ))));
        }
        names
    };
    let columns_sql = columns
        .iter()
        .map(|column| quote(column))
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    let prefix = match config.strategy.as_str() {
        "insert_ignore" => "INSERT IGNORE",
        "replace" => "REPLACE",
        _ => "INSERT",
    };
    step_statement(state, lease, &format!("USE {db_q}"), deadline).await?;
    step_statement(state, lease, "SET autocommit=0", deadline).await?;
    let mut pending = if config.first_row_header {
        None
    } else {
        Some(first)
    };
    loop {
        #[cfg(feature = "test-faults")]
        if let Ok(millis) = std::env::var("LAGUN_TEST_IMPORT_LOOP_DELAY_MS")
            && let Ok(millis) = millis.parse::<u64>()
        {
            tokio::time::sleep(std::time::Duration::from_millis(millis)).await;
        }
        if Instant::now() > deadline {
            return Err(ImportFailure::Timeout(format!(
                "Import exceeded the {}-second limit after {} rows",
                state.config.import_max_runtime.as_secs_f64(),
                rows_processed
            )));
        }
        let (batch, next_pending, eof) = blocking(|| {
            read_batch(
                reader,
                pending,
                config.batch_size as usize,
                state.config.import_max_batch_bytes,
            )
        })?;
        pending = next_pending;
        if batch.is_empty() {
            break;
        }
        for (offset, row) in batch.iter().enumerate() {
            let source_row =
                *rows_processed + offset as i64 + if config.first_row_header { 2 } else { 1 };
            if row.len() != columns.len() {
                return Err(ImportFailure::Other(format!(
                    "CSV row {source_row} has {} fields; expected {}",
                    row.len(),
                    columns.len()
                )));
            }
        }
        let mut values = Vec::with_capacity(batch.len());
        for row in &batch {
            let cells = row
                .iter()
                .map(|cell| {
                    if cell.is_empty() && !config.preserve_empty_strings {
                        "NULL".to_string()
                    } else {
                        literal(cell)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            values.push(format!("({cells})"));
        }
        let sql = format!(
            "{prefix} INTO {db_q}.{table_q} ({columns_sql}) VALUES {}",
            values.join(", ")
        );
        match run_statement(
            lease,
            &sql,
            remaining(deadline, state.config.import_max_runtime),
        )
        .await
        {
            Ok((affected, _)) => {
                *rows_processed += batch.len() as i64;
                *rows_imported += affected.max(0);
                collect_warnings(state, lease, warnings).await;
            }
            Err(ExecFailure::Timeout) => {
                return Err(ImportFailure::Timeout(format!(
                    "Import exceeded the {}-second limit after {} rows",
                    state.config.import_max_runtime.as_secs_f64(),
                    rows_processed
                )));
            }
            Err(ExecFailure::Mysql(message)) => return Err(ImportFailure::Other(message)),
            Err(ExecFailure::Cancelled) => {
                return Err(ImportFailure::Other("Import was cancelled".to_string()));
            }
        }
        if eof {
            break;
        }
    }
    step_statement(state, lease, "COMMIT", deadline).await?;
    step_statement(state, lease, "SET autocommit=1", deadline).await?;
    Ok(())
}

async fn step_statement(
    state: &Arc<AppState>,
    lease: &mut Lease,
    sql: &str,
    deadline: Instant,
) -> Result<(), ImportFailure> {
    match run_statement(
        lease,
        sql,
        remaining(deadline, state.config.import_max_runtime),
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(ExecFailure::Timeout) => Err(ImportFailure::Timeout(format!(
            "Import exceeded the {}-second limit",
            state.config.import_max_runtime.as_secs_f64()
        ))),
        Err(error) => Err(ImportFailure::Other(error.to_string())),
    }
}

async fn collect_warnings(state: &Arc<AppState>, lease: &mut Lease, warnings: &mut Vec<String>) {
    if warnings.len() > 100 {
        return;
    }
    if let Ok(outcome) = run_query(
        lease,
        "SHOW WARNINGS",
        state.config.query_max_result_rows,
        Duration::from_secs(5),
    )
    .await
    {
        for row in outcome.rows {
            if warnings.len() >= 100 {
                warnings.push("Additional MySQL warnings omitted.".to_string());
                break;
            }
            let level = row.first().and_then(Value::as_str).unwrap_or_default();
            let code = row.get(1).and_then(Value::as_i64).unwrap_or(0);
            let message = row.get(2).and_then(Value::as_str).unwrap_or_default();
            warnings.push(format!("{level} {code}: {message}"));
        }
    }
}

async fn import_dump(
    state: &Arc<AppState>,
    session_id: &str,
    acting: Option<&str>,
    config: &ImportConfig,
    staged: &Arc<NamedTempFile>,
    session: &crate::models::SessionRead,
) -> Result<ImportResult, ApiError> {
    let staged_for_open = Arc::clone(staged);
    let encoding = config.encoding.clone();
    let reader = run_blocking(move || open_text_reader(&staged_for_open, &encoding)).await?;
    let mut statements =
        crate::sql::split::SqlStatementReader::new(reader, state.config.import_max_statement_bytes);
    let scope = effective_scope(session);
    let mut lease = state
        .pools
        .acquire(session_id, acting)
        .await
        .map_err(ApiError::from)?;
    let deadline = Instant::now() + state.config.import_max_runtime;
    let db_q = quote(&config.database)?;
    if let Err(error) = run_statement(
        &mut lease,
        &format!("USE {db_q}"),
        remaining(deadline, state.config.import_max_runtime),
    )
    .await
    {
        lease.disconnect().await;
        return Ok(ImportResult {
            ok: false,
            rows_processed: 0,
            rows_imported: 0,
            method: "mysql_dump".to_string(),
            error: Some(error.to_string()),
            warnings: Vec::new(),
            statements_processed: 0,
            statements_succeeded: 0,
            error_statement: None,
            error_line: None,
            partial: false,
        });
    }
    let mut processed = 0i64;
    let mut succeeded = 0i64;
    let mut rows_imported = 0i64;
    let mut error: Option<String> = None;
    let mut error_statement: Option<String> = None;
    let mut error_line: Option<i64> = None;
    let mut timed_out = false;
    let mut current_db = config.database.clone();
    loop {
        let (statement, statement_line) = match blocking(|| statements.next_statement()) {
            Ok(Some(statement)) => statement,
            Ok(None) => break,
            Err(parse_error) => {
                error = Some(format!("SQL parse error: {parse_error}"));
                break;
            }
        };
        if Instant::now() > deadline {
            error = Some(format!(
                "Import exceeded the {}-second limit after {processed} statements",
                state.config.import_max_runtime.as_secs_f64()
            ));
            break;
        }
        processed += 1;
        if let Some(message) = check_dump_scope(&statement, &mut current_db, scope.as_ref()) {
            error = Some(message);
            error_statement = Some(statement_preview(&statement));
            error_line = Some(statement_line);
            break;
        }
        match run_statement(
            &mut lease,
            &statement,
            remaining(deadline, state.config.import_max_runtime),
        )
        .await
        {
            Ok((affected, _)) => {
                succeeded += 1;
                rows_imported += affected.max(0);
            }
            Err(ExecFailure::Timeout) => {
                timed_out = true;
                error = Some(format!(
                    "Import exceeded the {}-second limit after {processed} statements",
                    state.config.import_max_runtime.as_secs_f64()
                ));
                error_statement = Some(statement_preview(&statement));
                error_line = Some(statement_line);
                break;
            }
            Err(ExecFailure::Mysql(message)) => {
                error = Some(message);
                error_statement = Some(statement_preview(&statement));
                error_line = Some(statement_line);
                break;
            }
            Err(ExecFailure::Cancelled) => {
                error = Some("Import was cancelled".to_string());
                break;
            }
        }
    }
    if timed_out {
        let _ = state.pools.kill_thread(session_id, lease.thread_id()).await;
    } else if error.is_some() {
        let _ = run_statement(&mut lease, "ROLLBACK", Duration::from_secs(5)).await;
    }
    lease.disconnect().await;
    let ok = error.is_none();
    let partial = error.is_some() && succeeded > 0;
    Ok(ImportResult {
        ok,
        rows_processed: 0,
        rows_imported,
        method: "mysql_dump".to_string(),
        error,
        warnings: Vec::new(),
        statements_processed: processed,
        statements_succeeded: succeeded,
        error_statement,
        error_line,
        partial,
    })
}

#[derive(Debug)]
enum ImportFailure {
    Timeout(String),
    Other(String),
    Api(ApiError),
}

impl From<ImportFailure> for ApiError {
    fn from(value: ImportFailure) -> Self {
        match value {
            ImportFailure::Api(error) => error,
            ImportFailure::Timeout(message) | ImportFailure::Other(message) => {
                ApiError::internal(message)
            }
        }
    }
}

fn read_record(
    reader: &mut csv::Reader<Box<dyn Read + Send>>,
) -> Result<Option<Vec<String>>, ImportFailure> {
    let mut records = reader.records();
    match records.next() {
        Some(Ok(record)) => Ok(Some(record.iter().map(str::to_string).collect())),
        Some(Err(error)) => Err(ImportFailure::Api(ApiError::bad_request(format!(
            "CSV parse error: {error}"
        )))),
        None => Ok(None),
    }
}

type CsvBatch = (Vec<Vec<String>>, Option<Vec<String>>, bool);

fn read_batch(
    reader: &mut csv::Reader<Box<dyn Read + Send>>,
    pending: Option<Vec<String>>,
    max_rows: usize,
    max_bytes: usize,
) -> Result<CsvBatch, ImportFailure> {
    let mut rows = Vec::new();
    let mut pending_row = pending;
    let mut batch_bytes = 0usize;
    let mut records = reader.records();
    while rows.len() < max_rows {
        let row = if let Some(row) = pending_row.take() {
            row
        } else {
            match records.next() {
                Some(Ok(record)) => record.iter().map(str::to_string).collect(),
                Some(Err(error)) => {
                    return Err(ImportFailure::Api(ApiError::bad_request(format!(
                        "CSV parse error: {error}"
                    ))));
                }
                None => return Ok((rows, None, true)),
            }
        };
        let row_bytes = row.iter().map(|value| value.len()).sum::<usize>() + row.len();
        if row_bytes > max_bytes {
            return Err(ImportFailure::Other(format!(
                "CSV row exceeds the {max_bytes}-byte batch limit"
            )));
        }
        if !rows.is_empty() && batch_bytes + row_bytes > max_bytes {
            pending_row = Some(row);
            break;
        }
        rows.push(row);
        batch_bytes += row_bytes;
    }
    Ok((rows, pending_row, false))
}

fn validate_columns(columns: &[String]) -> Result<(), ImportFailure> {
    if columns.is_empty() || columns.iter().any(|column| column.trim().is_empty()) {
        return Err(ImportFailure::Api(ApiError::bad_request(
            "CSV header columns must not be empty",
        )));
    }
    let mut unique = std::collections::HashSet::new();
    if columns.iter().any(|column| !unique.insert(column.clone())) {
        return Err(ImportFailure::Api(ApiError::bad_request(
            "CSV header columns must be unique",
        )));
    }
    Ok(())
}

fn check_dump_scope(
    statement: &str,
    current_db: &mut String,
    scope: Option<&std::collections::HashSet<String>>,
) -> Option<String> {
    let Some(scope) = scope else {
        if let Some(target) = statement_kind_use(statement) {
            *current_db = target;
        }
        return None;
    };
    let kind = crate::sql::statement_kind(statement).unwrap_or_default();
    if matches!(kind.as_str(), "PREPARE" | "EXECUTE" | "DEALLOCATE" | "CALL") {
        return Some(
            "Statement uses dynamic SQL, whose target cannot be checked against this connection's allowed databases."
                .to_string(),
        );
    }
    if let Some(target) = statement_kind_use(statement) {
        if !scope.contains(&target) {
            return Some(format!(
                "Statement targets '{target}', which is outside this connection's allowed databases."
            ));
        }
        *current_db = target;
        return None;
    }
    if matches!(kind.as_str(), "CREATE" | "DROP" | "ALTER")
        && (statement.to_ascii_uppercase().contains(" DATABASE ")
            || statement.to_ascii_uppercase().contains(" SCHEMA "))
    {
        if let Some(database) = crate::sql::target_database(statement) {
            if !scope.contains(&database) {
                return Some(format!(
                    "Statement targets '{database}', which is outside this connection's allowed databases."
                ));
            }
            return None;
        }
        return Some(
            "Statement uses dynamic SQL, whose target cannot be checked against this connection's allowed databases."
                .to_string(),
        );
    }
    if let Some((schema, _)) = crate::sql::target_table(statement) {
        if let Some(schema) = schema {
            if !scope.contains(&schema) {
                return Some(format!(
                    "Statement targets '{schema}', which is outside this connection's allowed databases."
                ));
            }
            return None;
        }
        if !scope.contains(current_db) {
            return Some(
                "Statement uses dynamic SQL, whose target cannot be checked against this connection's allowed databases."
                    .to_string(),
            );
        }
        return None;
    }
    for schema in crate::sql::referenced_schemas(statement) {
        if crate::sql::is_exempt_schema(&schema) {
            continue;
        }
        if !scope.contains(&schema) {
            return Some(format!(
                "Statement targets '{schema}', which is outside this connection's allowed databases."
            ));
        }
    }
    None
}

fn statement_kind_use(statement: &str) -> Option<String> {
    let unwrapped = crate::sql::unwrap_executable_comments(statement);
    let tokens = crate::sql::tokenize(&unwrapped);
    if !tokens.first().is_some_and(|token| {
        token.kind == crate::sql::TokenKind::Word && token.text.eq_ignore_ascii_case("USE")
    }) {
        return None;
    }
    let name = tokens.get(1)?;
    if matches!(
        name.kind,
        crate::sql::TokenKind::Word | crate::sql::TokenKind::Identifier
    ) {
        Some(name.text.clone())
    } else {
        None
    }
}

fn statement_preview(statement: &str) -> String {
    statement
        .chars()
        .take(500)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote(name: &str) -> Result<String, ImportFailure> {
    crate::db::util::quote_ident(name)
        .map_err(|error| ImportFailure::Api(ApiError::bad_request(error.to_string())))
}

fn literal(value: &str) -> String {
    crate::db::util::escape_json_string(value)
}

fn blocking<T>(operation: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::CurrentThread
    {
        operation()
    } else {
        tokio::task::block_in_place(operation)
    }
}

fn remaining(deadline: Instant, total: Duration) -> Duration {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Duration::from_millis(100)
    } else {
        left.min(total)
    }
}

async fn run_blocking<T: Send + 'static>(operation: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(operation)
        .await
        .expect("blocking IO task")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::collections::HashSet;
    use std::io::Read;

    use super::*;

    fn csv_reader_from(data: &str) -> csv::Reader<Box<dyn Read + Send>> {
        csv::ReaderBuilder::new()
            .has_headers(false)
            .flexible(true)
            .from_reader(Box::new(std::io::Cursor::new(data.as_bytes().to_vec())))
    }

    #[test]
    fn bound_cell_truncates_only_long_values() {
        assert_eq!(bound_cell("short"), "short");
        let exact = "x".repeat(PREVIEW_CELL_CHARS);
        assert_eq!(bound_cell(&exact), exact);
        let long = "y".repeat(PREVIEW_CELL_CHARS + 1);
        let bounded = bound_cell(&long);
        assert!(bounded.ends_with('…'));
        assert_eq!(bounded.chars().count(), PREVIEW_CELL_CHARS + 1);
    }

    #[test]
    fn validate_columns_rejects_empty_and_duplicate_names() {
        assert!(validate_columns(&[]).is_err());
        assert!(validate_columns(&["".into()]).is_err());
        assert!(validate_columns(&["id".into(), "id".into()]).is_err());
        assert!(validate_columns(&["id".into(), "name".into()]).is_ok());
    }

    #[test]
    fn read_record_and_batches_cover_eof_pending_and_limits() {
        let mut empty = csv_reader_from("");
        assert!(read_record(&mut empty).expect("empty record").is_none());

        let mut reader = csv_reader_from("a,b\n1,2\n3,4\n");
        let first = read_record(&mut reader).expect("first").expect("row");
        assert_eq!(first, ["a", "b"]);
        let (batch, pending, eof) = read_batch(&mut reader, Some(first), 1, 1024).expect("batch 1");
        assert_eq!(batch, vec![vec!["a".to_string(), "b".to_string()]]);
        assert!(pending.is_none());
        assert!(!eof);
        let (batch, pending, eof) = read_batch(&mut reader, pending, 1, 1024).expect("batch 2");
        assert_eq!(batch, vec![vec!["1".to_string(), "2".to_string()]]);
        assert!(pending.is_none());
        assert!(!eof);
        let (batch, pending, eof) = read_batch(&mut reader, pending, 10, 1024).expect("batch 3");
        assert_eq!(batch, vec![vec!["3".to_string(), "4".to_string()]]);
        assert!(pending.is_none());
        assert!(eof);

        let mut tiny = csv_reader_from("long,row\n");
        let error = read_batch(&mut tiny, None, 10, 2).expect_err("row limit");
        assert!(matches!(error, ImportFailure::Other(_)));

        let mut split = csv_reader_from("aa,bb\ncc,dd\n");
        let first = read_record(&mut split).expect("row").expect("some");
        let (batch, pending, eof) = read_batch(&mut split, Some(first), 10, 10).expect("split");
        assert_eq!(batch.len(), 1);
        assert!(pending.is_some());
        assert!(!eof);

        let (batch, pending, eof) = read_batch(&mut csv_reader_from(""), None, 10, 8).expect("eof");
        assert!(batch.is_empty());
        assert!(pending.is_none());
        assert!(eof);
    }

    #[test]
    fn dump_scope_handles_use_dynamic_sql_and_tables() {
        let mut current = "app".to_string();
        assert!(check_dump_scope("USE reporting", &mut current, None).is_none());
        assert_eq!(current, "reporting");

        let scope: HashSet<String> = ["app".to_string()].into_iter().collect();
        for sql in [
            "PREPARE q FROM 'SELECT 1'",
            "EXECUTE q",
            "DEALLOCATE PREPARE q",
            "CALL app.refresh()",
        ] {
            let error = check_dump_scope(sql, &mut current, Some(&scope)).expect("dynamic");
            assert!(error.contains("dynamic SQL"), "{sql}: {error}");
        }

        let error = check_dump_scope("USE other", &mut current, Some(&scope)).expect("scope use");
        assert!(error.contains("other"), "{error}");
        assert!(check_dump_scope("USE app", &mut current, Some(&scope)).is_none());

        let error =
            check_dump_scope("CREATE DATABASE other", &mut current, Some(&scope)).expect("db");
        assert!(error.contains("other"), "{error}");
        assert!(check_dump_scope("CREATE DATABASE app", &mut current, Some(&scope)).is_none());
        let error = check_dump_scope("INSERT INTO other.t VALUES (1)", &mut current, Some(&scope))
            .expect("schema");
        assert!(error.contains("other"), "{error}");
        assert!(
            check_dump_scope("INSERT INTO app.t VALUES (1)", &mut current, Some(&scope)).is_none()
        );

        current = "other".to_string();
        let error = check_dump_scope("INSERT INTO t VALUES (1)", &mut current, Some(&scope))
            .expect("current");
        assert!(error.contains("dynamic SQL"), "{error}");

        let error =
            check_dump_scope("SELECT * FROM other.t", &mut current, Some(&scope)).expect("select");
        assert!(error.contains("other"), "{error}");
        assert!(check_dump_scope("SELECT * FROM app.t", &mut current, Some(&scope)).is_none());
        assert!(
            check_dump_scope(
                "SELECT * FROM information_schema.tables",
                &mut current,
                Some(&scope),
            )
            .is_none()
        );
        assert!(check_dump_scope("SET NAMES utf8mb4", &mut current, Some(&scope)).is_none());
    }

    #[test]
    fn csv_io_errors_are_reported_as_client_errors() {
        struct FailingReader;
        impl Read for FailingReader {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk failed"))
            }
        }
        let mut reader: csv::Reader<Box<dyn Read + Send>> = csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(Box::new(FailingReader));
        assert!(matches!(
            read_record(&mut reader),
            Err(ImportFailure::Api(_))
        ));
        let mut reader: csv::Reader<Box<dyn Read + Send>> = csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(Box::new(FailingReader));
        assert!(matches!(
            read_batch(&mut reader, None, 10, 1024),
            Err(ImportFailure::Api(_))
        ));
    }

    #[test]
    fn statement_use_and_preview_cover_identifier_shapes() {
        assert_eq!(statement_kind_use("USE app"), Some("app".to_string()));
        assert_eq!(statement_kind_use("use `app`"), Some("app".to_string()));
        assert_eq!(statement_kind_use("USE"), None);
        assert_eq!(statement_kind_use("SELECT 1"), None);
        assert_eq!(statement_kind_use("USE 'app'"), None);
        assert_eq!(statement_kind_use(""), None);

        assert_eq!(statement_preview("SELECT   1"), "SELECT 1");
        let long = "word ".repeat(200);
        assert!(statement_preview(&long).chars().count() <= 500 + 1);
    }

    #[test]
    fn quote_and_literal_cover_escaping() {
        assert_eq!(quote("items").expect("quote"), "`items`");
        assert!(quote("").is_err());
        assert_eq!(quote("bad`name").expect("escape backtick"), "`bad``name`");
        assert_eq!(literal("plain"), "'plain'");
        assert_eq!(literal("O'Brien"), "'O''Brien'");
        assert_eq!(literal("line\nbreak"), "'line\nbreak'");
        assert!(literal("back\\slash").starts_with("CONVERT(0x"));
    }

    fn config() -> ImportConfig {
        serde_json::from_value(serde_json::json!({
            "database": "app", "table": "items", "format": "csv"
        }))
        .unwrap()
    }

    fn staged(contents: &[u8]) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(contents).unwrap();
        file.flush().unwrap();
        file
    }

    #[test]
    fn validate_config_rejects_every_invalid_shape() {
        assert!(validate_config(&config()).is_ok());
        let cases: Vec<fn(&mut ImportConfig)> = vec![
            |config| config.format = "xml".into(),
            |config| config.database = "  ".into(),
            |config| config.table = None,
            |config| config.table = Some(String::new()),
            |config| config.delimiter = String::new(),
            |config| config.delimiter = "ab".into(),
            |config| config.quotechar = "ab".into(),
            |config| config.escapechar = "ab".into(),
            |config| {
                config.delimiter = ",".into();
                config.quotechar = ",".into();
            },
            |config| {
                config.delimiter = ",".into();
                config.escapechar = ",".into();
            },
            |config| config.batch_size = 0,
            |config| config.batch_size = 10_001,
            |config| config.strategy = "upsert".into(),
            |config| config.encoding = "made-up".into(),
        ];
        for (index, mutate) in cases.into_iter().enumerate() {
            let mut config = config();
            mutate(&mut config);
            assert!(validate_config(&config).is_err(), "case {index}");
        }
        // A dump import does not require a table or CSV-specific differences.
        let mut empty_chars = config();
        empty_chars.format = "csv".into();
        empty_chars.quotechar.clear();
        empty_chars.escapechar.clear();
        assert!(validate_config(&empty_chars).is_ok());
        let mut same_chars = config();
        same_chars.quotechar = "'".into();
        same_chars.escapechar = "'".into();
        assert!(validate_config(&same_chars).is_ok());
        let mut dump = config();
        dump.format = "mysql_dump".into();
        dump.table = None;
        dump.delimiter = "|".into();
        dump.quotechar = "|".into();
        assert!(validate_config(&dump).is_ok());
    }

    #[test]
    fn csv_preview_truncates_and_names_columns() {
        let file = staged(b"id,name\n1,\"Widget, Deluxe\"\n2,Plain\n");
        let preview = preview_csv(&config(), &file).unwrap();
        assert_eq!(preview.columns, ["id", "name"]);
        assert_eq!(preview.rows[0], ["1", "Widget, Deluxe"]);
        assert_eq!(preview.total_lines_sampled, 2);
        assert_eq!(preview.format, "csv");

        let mut no_header = config();
        no_header.first_row_header = false;
        let preview = preview_csv(&no_header, &file).unwrap();
        assert_eq!(preview.columns, ["col_1", "col_2"]);
        assert_eq!(preview.rows.len(), 3);

        let long = format!("id\n{}\n", "x".repeat(PREVIEW_CELL_CHARS + 5));
        let preview = preview_csv(&config(), &staged(long.as_bytes())).unwrap();
        assert!(preview.rows[0][0].ends_with('…'));

        let many = format!(
            "id\n{}",
            (0..20).map(|i| format!("{i}\n")).collect::<String>()
        );
        let preview = preview_csv(&config(), &staged(many.as_bytes())).unwrap();
        assert_eq!(preview.rows.len(), 10);
        assert_eq!(preview.total_lines_sampled, 10);

        assert!(preview_csv(&config(), &staged(b"")).is_err());
    }

    #[test]
    fn csv_reader_honours_quoting_and_escape_options() {
        let file = staged(b"a;b\n1;2\n");
        let mut config = config();
        config.delimiter = ";".into();
        let mut reader = csv_reader(&file, &config).unwrap();
        let record = reader.records().next().unwrap().unwrap();
        assert_eq!(&record[0], "a");

        config.quotechar = String::new();
        config.escapechar = String::new();
        let mut reader = csv_reader(&file, &config).unwrap();
        assert_eq!(&reader.records().next().unwrap().unwrap()[1], "b");

        config.quotechar = "'".into();
        config.escapechar = "'".into();
        let mut reader = csv_reader(&file, &config).unwrap();
        assert_eq!(&reader.records().next().unwrap().unwrap()[0], "a");

        config.encoding = "not-an-encoding".into();
        assert!(csv_reader(&file, &config).is_err());
        assert!(open_text_reader(&file, "utf-16le").is_ok());
        assert!(open_text_reader(&file, "bogus").is_err());
    }

    #[test]
    fn dump_preview_lists_statements_and_reports_parse_errors() {
        let file = staged(b"SELECT 1;\nSELECT 2;\n");
        let mut config = config();
        config.format = "mysql_dump".into();
        config.table = None;
        let preview = preview_dump(&config, &file).unwrap();
        assert_eq!(preview.statements.len(), 2);
        assert_eq!(preview.statements[0].line, 1);
        assert_eq!(preview.statements[0].sql, "SELECT 1");
        assert_eq!(preview.format, "mysql_dump");
        assert!(preview.columns.is_empty());

        assert!(preview_dump(&config, &staged(b"SELECT 'unterminated")).is_err());
        let preview = preview_dump(&config, &staged(b"")).unwrap();
        assert!(preview.statements.is_empty());
    }

    #[tokio::test]
    async fn blocking_helper_works_on_the_current_thread_runtime() {
        assert_eq!(blocking(|| 7), 7);
        assert!(
            remaining(
                Instant::now() - Duration::from_secs(1),
                Duration::from_secs(2)
            ) >= Duration::from_millis(100)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_helper_runs_inline_without_a_blocking_pool() {
        assert_eq!(blocking(|| 9), 9);
    }

    #[test]
    fn import_failures_map_to_api_errors() {
        let api: ApiError = ImportFailure::Api(ApiError::bad_request("bad")).into();
        assert_eq!(api.status, axum::http::StatusCode::BAD_REQUEST);
        let timeout: ApiError = ImportFailure::Timeout("slow".into()).into();
        assert_eq!(
            timeout.status,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(timeout.to_string(), "slow");
        let other: ApiError = ImportFailure::Other("failed".into()).into();
        assert_eq!(other.to_string(), "failed");
        assert!(format!("{:?}", ImportFailure::Other("x".into())).contains("Other"));
    }

    #[test]
    fn dump_scope_covers_database_ddl_and_unqualified_targets() {
        let scope: HashSet<String> = ["app".to_string()].into_iter().collect();
        let mut current = "app".to_string();
        assert!(
            check_dump_scope("DROP SCHEMA other", &mut current, Some(&scope))
                .unwrap()
                .contains("other")
        );
        assert!(check_dump_scope("DROP SCHEMA app", &mut current, Some(&scope)).is_none());
        assert!(
            check_dump_scope("CREATE DATABASE ", &mut current, Some(&scope))
                .unwrap()
                .contains("dynamic SQL")
        );
        current = "app".to_string();
        assert!(check_dump_scope("INSERT INTO t VALUES (1)", &mut current, Some(&scope)).is_none());
        assert!(check_dump_scope("DELETE FROM t WHERE id=1", &mut current, Some(&scope)).is_none());
        // A statement with only exempt references passes.
        assert!(check_dump_scope("SELECT * FROM sys.x", &mut current, Some(&scope)).is_none());
        // Called without scope, USE still updates the current database.
        let mut current = "app".to_string();
        assert!(check_dump_scope("USE reporting", &mut current, None).is_none());
        assert_eq!(current, "reporting");
    }

    #[test]
    fn sampled_csv_records_report_parse_errors() {
        let records = vec![Err(csv::Error::from(std::io::Error::other(
            "injected read failure",
        )))]
        .into_iter();
        let error = sample_csv_records(records).unwrap_err();
        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
    }
}
