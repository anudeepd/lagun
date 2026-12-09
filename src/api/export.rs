//! Streaming exports: INSERT/DELETE SQL and CSV.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::{Extension, Multipart, Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use mysql_async::prelude::Queryable;
use mysql_async::{Column, Value as MyValue};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::auth::Identity;
use crate::db::exec::format_mysql_error;
use crate::db::pool::Lease;
use crate::db::value::{columns_to_names, value_to_sql_literal};
use crate::error::{ApiError, Detail};
use crate::state::{AppState, effective_scope, require_db_scope};

use super::validation_error;

const EXPORT_STREAM_CHARS: usize = 256 * 1024;
const MAX_PK_ROWS: usize = 10_000;
const MAX_PK_COLUMNS: usize = 50_000;

#[derive(Clone, Deserialize)]
pub struct ExportRequest {
    pub database: String,
    #[serde(default)]
    pub table: Option<String>,
    #[serde(default)]
    pub sql: Option<String>,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default = "default_batch_size")]
    pub batch_size: i64,
    #[serde(default = "default_insert_mode")]
    pub insert_mode: String,
    #[serde(default)]
    pub include_schema: bool,
    #[serde(default)]
    pub exclude_auto_increment: bool,
    #[serde(default)]
    pub pk_values: Option<Vec<serde_json::Map<String, Value>>>,
    #[serde(default = "default_csv_delimiter")]
    pub csv_delimiter: String,
    #[serde(default = "default_csv_quotechar")]
    pub csv_quotechar: String,
    #[serde(default)]
    pub csv_escapechar: String,
    #[serde(default = "default_csv_lineterminator")]
    pub csv_lineterminator: String,
    #[serde(default = "default_csv_encoding")]
    pub csv_encoding: String,
}

fn default_format() -> String {
    "insert".into()
}
fn default_batch_size() -> i64 {
    500
}
fn default_insert_mode() -> String {
    "single".into()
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
fn default_csv_encoding() -> String {
    "utf-8".into()
}

#[derive(Debug)]
enum ExportError {
    Timeout(String),
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Insert,
    Delete,
    DeleteInsert,
    Csv,
}

pub async fn export_data(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(request): Json<ExportRequest>,
) -> Result<Response, ApiError> {
    start_export(state, identity, session_id, request).await
}

pub async fn download_export(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    let mut config_text: Option<String> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(crate::api::common::bad_request_display)?
    {
        if field.name() == Some("config") {
            let text = field
                .text()
                .await
                .map_err(crate::api::common::bad_request_display)?;
            config_text = Some(text);
            break;
        }
    }
    let Some(config_text) = config_text else {
        return Err(validation_error("config", "Field required"));
    };
    let request: ExportRequest = serde_json::from_str(&config_text).map_err(|error| {
        ApiError::unprocessable(Detail::Json(serde_json::json!([{
            "type": "json_invalid",
            "loc": ["body", "config"],
            "msg": error.to_string(),
            "input": serde_json::Value::Null,
        }])))
    })?;
    start_export(state, identity, session_id, request).await
}

async fn start_export(
    state: Arc<AppState>,
    identity: Identity,
    session_id: String,
    request: ExportRequest,
) -> Result<Response, ApiError> {
    let session = state
        .store
        .get_session(&session_id, identity.username.as_deref())
        .await?
        .ok_or_else(|| ApiError::not_found("Session not found"))?;
    validate_request(&request)?;
    if request.sql.is_some() && request.table.is_some() {
        return Err(ApiError::bad_request(
            "Provide either 'table' or 'sql', not both",
        ));
    }
    require_db_scope(&session, Some(&request.database))?;
    let select_sql = build_select(&request)?;
    if let Some(sql) = &request.sql {
        validate_raw_export_sql(sql, &session)?;
    }

    // `validate_request` has already rejected every other value.
    let format = match request.format.as_str() {
        "insert" => Format::Insert,
        "delete+insert" => Format::DeleteInsert,
        "csv" => Format::Csv,
        _ => Format::Delete,
    };

    let permit = tokio::time::timeout(
        state.config.export_queue_timeout,
        state.export_slots.clone().acquire_owned(),
    )
    .await
    .map_err(|_| busy_export())?
    .map_err(|_| busy_export())?;

    let (sender, receiver) = mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    let database_part = safe_filename_part(&request.database);
    let table_part = safe_filename_part(request.table.as_deref().unwrap_or("query"));
    let (media, filename) = match format {
        Format::Insert => (
            "text/plain; charset=utf-8".to_string(),
            format!("{database_part}_{table_part}_insert.sql"),
        ),
        Format::Delete => (
            "text/plain; charset=utf-8".to_string(),
            format!("{database_part}_{table_part}_delete.sql"),
        ),
        Format::DeleteInsert => (
            "text/plain; charset=utf-8".to_string(),
            format!("{database_part}_{table_part}_delete_insert.sql"),
        ),
        Format::Csv => {
            let encoding = request.csv_encoding.replace("-sig", "");
            (
                format!("text/csv; charset={encoding}"),
                format!("{database_part}_{table_part}.csv"),
            )
        }
    };
    let text_plain = media.starts_with("text/plain");
    let task_state = state.clone();
    let task_sender = sender.clone();
    let task_request = request.clone();
    let task_session = session_id.clone();
    let acting = identity.username.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let result = stream_export(
            task_state.clone(),
            task_session.clone(),
            acting.clone(),
            task_request.clone(),
            select_sql,
            format,
            task_sender.clone(),
        )
        .await;
        if let Err(error) = result {
            let message = match error {
                ExportError::Timeout(message) | ExportError::Other(message) => message,
            };
            tracing::warn!(error = %message, "export failed");
            if text_plain {
                let marker = format!("-- Lagun export FAILED: {message}\n");
                let _ = task_sender.send(Ok(Bytes::from(marker))).await;
            }
        }
    });

    let mut response = Body::from_stream(ReceiverStream::new(receiver)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        crate::api::common::header_value_or(&media, "application/octet-stream"),
    );
    let value = crate::api::common::header_value_or(
        &format!("attachment; filename=\"{filename}\""),
        "attachment",
    );
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, value);
    Ok(response)
}

fn busy_export() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "Server is busy exporting. Try again shortly.",
    )
    .with_header(header::RETRY_AFTER, HeaderValue::from_static("5"))
}

async fn stream_export(
    state: Arc<AppState>,
    session_id: String,
    acting: Option<String>,
    request: ExportRequest,
    select_sql: String,
    format: Format,
    sender: mpsc::Sender<Result<Bytes, std::io::Error>>,
) -> Result<(), ExportError> {
    let started = Instant::now();
    let deadline = started + state.config.export_max_runtime;
    let mut lease = state
        .pools
        .acquire(&session_id, acting.as_deref())
        .await
        .map_err(|error| ExportError::Other(error.to_string()))?;
    let result = stream_on_lease(
        &state,
        &mut lease,
        &request,
        &select_sql,
        format,
        &sender,
        deadline,
    )
    .await;
    if matches!(result, Err(ExportError::Timeout(_))) {
        let _ = state
            .pools
            .kill_thread(&session_id, lease.thread_id())
            .await;
        lease.disconnect().await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn stream_on_lease(
    state: &Arc<AppState>,
    lease: &mut Lease,
    request: &ExportRequest,
    select_sql: &str,
    format: Format,
    sender: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    deadline: Instant,
) -> Result<(), ExportError> {
    let export_limit = state.config.export_max_runtime;
    let database = crate::db::util::quote_ident(&request.database)
        .expect("export request validation accepts database identifiers");
    run_with_deadline(
        lease.conn().query_drop(format!("USE {database}")),
        deadline,
        0,
        export_limit,
    )
    .await?;

    let ai_columns = if request.exclude_auto_increment && request.table.is_some() {
        auto_increment_columns(state, lease, request, deadline).await?
    } else {
        Vec::new()
    };
    let pk_columns = if format == Format::Delete || format == Format::DeleteInsert {
        primary_key_columns(state, lease, request, deadline).await?
    } else {
        Vec::new()
    };

    let mut query = run_with_deadline(
        lease.conn().query_iter(select_sql),
        deadline,
        0,
        export_limit,
    )
    .await?;
    let all_columns = columns_to_names(query.columns_ref());
    let kept: Vec<usize> = all_columns
        .iter()
        .enumerate()
        .filter(|(_, name)| !ai_columns.iter().any(|ai| ai == *name))
        .map(|(index, _)| index)
        .collect();
    let kept_names: Vec<String> = kept
        .iter()
        .map(|index| all_columns[*index].clone())
        .collect();

    let table_name = request.table.as_deref().unwrap_or("exported_data");
    let table_sql = if request.include_schema {
        format!(
            "{}.{}",
            crate::db::util::quote_ident(&request.database)
                .expect("export request validation accepts database identifiers"),
            crate::db::util::quote_ident(table_name)
                .expect("export request validation accepts table identifiers")
        )
    } else {
        crate::db::util::quote_ident(table_name)
            .expect("export request validation accepts table identifiers")
    };
    let table_label = if request.include_schema {
        format!("{}.{}", request.database, table_name)
    } else {
        table_name.to_string()
    };
    let columns_sql = kept_names
        .iter()
        .map(|name| {
            crate::db::util::quote_ident(name)
                .expect("export request validation accepts column identifiers")
        })
        .collect::<Vec<_>>()
        .join(", ");

    let csv = CsvWriter::new(request);
    let mut buffer = String::new();
    let mut exported = 0usize;

    match format {
        Format::Insert => {
            send_text(
                sender,
                &format!(
                    "-- Lagun export: {table_label}\n-- Format: INSERT ({})\n\n",
                    request.insert_mode
                ),
            )
            .await?;
        }
        Format::Delete => {
            send_text(
                sender,
                &format!("-- Lagun export: {table_label}\n-- Format: DELETE\n\n"),
            )
            .await?;
        }
        Format::DeleteInsert => {
            send_text(
                sender,
                &format!(
                    "-- Lagun export: {table_label}\n-- Format: DELETE+INSERT ({})\n\n",
                    request.insert_mode
                ),
            )
            .await?;
        }
        Format::Csv => {
            if request.csv_encoding == "utf-8-sig" {
                send_bytes(sender, Bytes::from_static(&[0xef, 0xbb, 0xbf])).await?;
            }
            let header: Vec<String> = kept_names
                .iter()
                .map(|name| csv.render(&neutralize_csv(name)))
                .collect();
            buffer.push_str(&header.join(&csv.delimiter.to_string()));
            buffer.push_str(&csv.terminator);
            flush_buffer(&mut buffer, request, sender, &csv).await?;
        }
    }

    let mut rows_in_statement = 0usize;
    let mut batch_values: Vec<String> = Vec::new();
    loop {
        let row = run_with_deadline(query.next(), deadline, exported, export_limit).await?;
        let Some(row) = row else {
            break;
        };
        exported += 1;
        match format {
            Format::Insert => {
                let values = kept
                    .iter()
                    .map(|index| {
                        value_to_sql_literal(
                            row.as_ref(*index)
                                .expect("export rows are never partially consumed"),
                            &query.columns_ref()[*index],
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                if request.insert_mode == "single" {
                    buffer.push_str(&format!(
                        "INSERT INTO {table_sql} ({columns_sql}) VALUES ({values});\n"
                    ));
                } else {
                    if rows_in_statement == 0 {
                        buffer
                            .push_str(&format!("INSERT INTO {table_sql} ({columns_sql}) VALUES\n"));
                    } else {
                        buffer.push_str(",\n");
                    }
                    buffer.push('(');
                    buffer.push_str(&values);
                    buffer.push(')');
                    rows_in_statement += 1;
                    if rows_in_statement == request.batch_size as usize {
                        buffer.push_str(";\n");
                        rows_in_statement = 0;
                    }
                }
            }
            Format::Delete => {
                let where_clause = where_clause(&all_columns, &row, &pk_columns, &kept_names);
                buffer.push_str(&format!("DELETE FROM {table_sql} WHERE {where_clause};\n"));
            }
            Format::DeleteInsert => {
                let where_clause = where_clause(&all_columns, &row, &pk_columns, &kept_names);
                if request.insert_mode == "single" {
                    let values = kept
                        .iter()
                        .map(|index| {
                            value_to_sql_literal(
                                row.as_ref(*index)
                                    .expect("export rows are never partially consumed"),
                                &query.columns_ref()[*index],
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    buffer.push_str(&format!(
                        "DELETE FROM {table_sql} WHERE {where_clause};\nINSERT INTO {table_sql} ({columns_sql}) VALUES ({values});\n"
                    ));
                } else {
                    let values = kept
                        .iter()
                        .map(|index| {
                            value_to_sql_literal(
                                row.as_ref(*index)
                                    .expect("export rows are never partially consumed"),
                                &query.columns_ref()[*index],
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    buffer.push_str(&format!("DELETE FROM {table_sql} WHERE {where_clause};\n"));
                    batch_values.push(values);
                    if batch_values.len() == request.batch_size as usize {
                        append_batch_insert(&mut buffer, &table_sql, &columns_sql, &batch_values);
                        batch_values.clear();
                    }
                }
            }
            Format::Csv => {
                let cells: Vec<String> = kept
                    .iter()
                    .map(|index| {
                        row.as_ref(*index)
                            .map(|value| csv_cell(value, &query.columns_ref()[*index]))
                            .unwrap_or_default()
                    })
                    .collect();
                for (index, cell) in cells.iter().enumerate() {
                    if index > 0 {
                        buffer.push(csv.delimiter);
                    }
                    buffer.push_str(&csv.render(&neutralize_csv(cell)));
                }
                buffer.push_str(&csv.terminator);
            }
        }
        if buffer.len() >= EXPORT_STREAM_CHARS {
            flush_buffer(&mut buffer, request, sender, &csv).await?;
        }
    }
    if rows_in_statement > 0 {
        buffer.push_str(";\n");
    }
    if !batch_values.is_empty() {
        append_batch_insert(&mut buffer, &table_sql, &columns_sql, &batch_values);
    }
    if !buffer.is_empty() {
        flush_buffer(&mut buffer, request, sender, &csv).await?;
    }
    if format != Format::Csv {
        send_text(
            sender,
            &format!("-- Lagun export complete: {exported} rows\n"),
        )
        .await?;
    }
    let _ = query.drop_result().await;
    Ok(())
}

fn append_batch_insert(buffer: &mut String, table_sql: &str, columns_sql: &str, values: &[String]) {
    buffer.push_str(&format!("INSERT INTO {table_sql} ({columns_sql}) VALUES\n"));
    for (index, row) in values.iter().enumerate() {
        if index > 0 {
            buffer.push_str(",\n");
        }
        buffer.push('(');
        buffer.push_str(row);
        buffer.push(')');
    }
    buffer.push_str(";\n");
}

async fn flush_buffer(
    buffer: &mut String,
    request: &ExportRequest,
    sender: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    _csv: &CsvWriter,
) -> Result<(), ExportError> {
    if buffer.is_empty() {
        return Ok(());
    }
    let text = std::mem::take(buffer);
    let bytes = if request.format == "csv" {
        match request.csv_encoding.as_str() {
            "ascii" => Bytes::from(text.replace(|character: char| !character.is_ascii(), "?")),
            _ => Bytes::from(text),
        }
    } else {
        Bytes::from(text)
    };
    send_bytes(sender, bytes).await
}

async fn send_text(
    sender: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    text: &str,
) -> Result<(), ExportError> {
    send_bytes(sender, Bytes::from(text.to_string())).await
}

async fn send_bytes(
    sender: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    bytes: Bytes,
) -> Result<(), ExportError> {
    sender
        .send(Ok(bytes))
        .await
        .map_err(|_| ExportError::Other("client disconnected".to_string()))
}

async fn run_with_deadline<T>(
    future: impl std::future::Future<Output = mysql_async::Result<T>>,
    deadline: Instant,
    exported: usize,
    total: Duration,
) -> Result<T, ExportError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ExportError::Timeout(format!(
            "Export exceeded the {}-second limit after {exported} rows",
            total.as_secs_f64()
        )));
    }
    match tokio::time::timeout(remaining.max(Duration::from_millis(100)), future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(ExportError::Other(format_mysql_error(&error))),
        Err(_) => Err(ExportError::Timeout(format!(
            "Export exceeded the {}-second limit after {exported} rows",
            total.as_secs_f64()
        ))),
    }
}

const AUTO_INCREMENT_COLUMNS_SQL: &str = "SELECT COLUMN_NAME FROM information_schema.COLUMNS \
     WHERE TABLE_SCHEMA={database} AND TABLE_NAME={table} AND EXTRA LIKE '%auto_increment%' \
     ORDER BY ORDINAL_POSITION";
const PRIMARY_KEY_COLUMNS_SQL: &str = "SELECT COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE \
     WHERE TABLE_SCHEMA={database} AND TABLE_NAME={table} AND CONSTRAINT_NAME='PRIMARY' \
     ORDER BY ORDINAL_POSITION";

async fn information_schema_columns(
    state: &Arc<AppState>,
    lease: &mut Lease,
    request: &ExportRequest,
    deadline: Instant,
    template: &str,
    missing_table: &str,
) -> Result<Vec<String>, ExportError> {
    let table = request.table.as_ref().expect(missing_table);
    let sql = template
        .replace("{database}", &sql_string(&request.database))
        .replace("{table}", &sql_string(table));
    let names: Vec<String> = run_with_deadline(
        lease.conn().query(sql),
        deadline,
        0,
        state.config.export_max_runtime,
    )
    .await?;
    Ok(names)
}

async fn auto_increment_columns(
    state: &Arc<AppState>,
    lease: &mut Lease,
    request: &ExportRequest,
    deadline: Instant,
) -> Result<Vec<String>, ExportError> {
    information_schema_columns(
        state,
        lease,
        request,
        deadline,
        AUTO_INCREMENT_COLUMNS_SQL,
        "auto-increment discovery requires a table",
    )
    .await
}

async fn primary_key_columns(
    state: &Arc<AppState>,
    lease: &mut Lease,
    request: &ExportRequest,
    deadline: Instant,
) -> Result<Vec<String>, ExportError> {
    information_schema_columns(
        state,
        lease,
        request,
        deadline,
        PRIMARY_KEY_COLUMNS_SQL,
        "delete exports require a table",
    )
    .await
}

fn where_clause(
    all_columns: &[String],
    row: &mysql_async::Row,
    pk_columns: &[String],
    kept_names: &[String],
) -> String {
    let columns = if pk_columns.is_empty() {
        kept_names
    } else {
        pk_columns
    };
    let mut parts = Vec::new();
    for name in columns {
        let index = all_columns
            .iter()
            .position(|column| column == name)
            .expect("export rows select every referenced column");
        let value = row
            .as_ref(index)
            .expect("export rows are never partially consumed");
        let column = &row.columns_ref()[index];
        match value {
            MyValue::NULL => parts.push(format!(
                "{} IS NULL",
                crate::db::util::quote_ident(name).unwrap_or_default()
            )),
            other => parts.push(format!(
                "{} = {}",
                crate::db::util::quote_ident(name).unwrap_or_default(),
                value_to_sql_literal(other, column)
            )),
        }
    }
    parts.join(" AND ")
}

fn csv_cell(value: &MyValue, column: &Column) -> String {
    match value {
        MyValue::NULL => String::new(),
        other => {
            let json = crate::db::value::value_to_json(other, column);
            match json {
                Value::Null => String::new(),
                Value::String(text) => text,
                other => other.to_string(),
            }
        }
    }
}

struct CsvWriter {
    delimiter: char,
    quote: Option<char>,
    escape: Option<char>,
    terminator: String,
}

impl CsvWriter {
    fn new(request: &ExportRequest) -> Self {
        Self {
            delimiter: request.csv_delimiter.chars().next().unwrap_or(','),
            quote: request.csv_quotechar.chars().next(),
            escape: request.csv_escapechar.chars().next(),
            terminator: request.csv_lineterminator.clone(),
        }
    }

    fn render(&self, field: &str) -> String {
        match self.quote {
            Some(quote) => {
                let mut rendered = String::with_capacity(field.len() + 2);
                rendered.push(quote);
                for character in field.chars() {
                    if character == quote || Some(character) == self.escape {
                        match self.escape {
                            Some(escape) if escape != quote => {
                                rendered.push(escape);
                                rendered.push(character);
                            }
                            _ => {
                                rendered.push(character);
                                rendered.push(character);
                            }
                        }
                    } else {
                        rendered.push(character);
                    }
                }
                rendered.push(quote);
                rendered
            }
            None => {
                let escape = self.escape.unwrap_or('\\');
                let mut rendered = String::with_capacity(field.len());
                for character in field.chars() {
                    if character == self.delimiter
                        || character == escape
                        || self.terminator.contains(character)
                    {
                        rendered.push(escape);
                    }
                    rendered.push(character);
                }
                rendered
            }
        }
    }
}

fn neutralize_csv(value: &str) -> String {
    let Some(first) = value.chars().next() else {
        return String::new();
    };
    if !matches!(first, '=' | '+' | '-' | '@' | '\t' | '\r') {
        return value.to_string();
    }
    if value.trim().parse::<f64>().is_ok() {
        return value.to_string();
    }
    format!("'{value}")
}

fn validate_request(request: &ExportRequest) -> Result<(), ApiError> {
    if !matches!(
        request.format.as_str(),
        "insert" | "delete" | "delete+insert" | "csv"
    ) {
        return Err(validation_error(
            "format",
            "Input should be 'insert', 'delete', 'delete+insert' or 'csv'",
        ));
    }
    if !(1..=10_000).contains(&request.batch_size) {
        return Err(validation_error(
            "batch_size",
            "Input should be between 1 and 10000",
        ));
    }
    if !matches!(request.insert_mode.as_str(), "batch" | "single") {
        return Err(validation_error(
            "insert_mode",
            "Input should be 'batch' or 'single'",
        ));
    }
    for (field, value) in [
        ("csv_delimiter", &request.csv_delimiter),
        ("csv_quotechar", &request.csv_quotechar),
        ("csv_escapechar", &request.csv_escapechar),
    ] {
        if value.chars().count() > 1 {
            return Err(validation_error(field, "must be 0 or 1 characters"));
        }
    }
    if request.csv_delimiter.is_empty() {
        return Err(validation_error(
            "csv_delimiter",
            "delimiter must not be empty",
        ));
    }
    if !matches!(request.csv_lineterminator.as_str(), "\r\n" | "\n" | "\r") {
        return Err(validation_error(
            "csv_lineterminator",
            "must be CRLF, LF, or CR",
        ));
    }
    if !request.csv_quotechar.is_empty() && request.csv_quotechar == request.csv_delimiter {
        return Err(validation_error(
            "csv_delimiter",
            "csv_delimiter and csv_quotechar must differ",
        ));
    }
    if !request.csv_escapechar.is_empty() && request.csv_escapechar == request.csv_delimiter {
        return Err(validation_error(
            "csv_escapechar",
            "csv_escapechar and csv_delimiter must differ",
        ));
    }
    if request.sql.is_some() && matches!(request.format.as_str(), "delete" | "delete+insert") {
        return Err(validation_error("sql", "DELETE exports require a table"));
    }
    if let Some(pk_values) = &request.pk_values {
        if request.table.is_none() {
            return Err(validation_error("pk_values", "pk_values require a table"));
        }
        if pk_values.is_empty() || pk_values.iter().any(|item| item.is_empty()) {
            return Err(validation_error(
                "pk_values",
                "pk_values must contain non-empty key objects",
            ));
        }
        if pk_values.len() > MAX_PK_ROWS {
            return Err(validation_error(
                "pk_values",
                "pk_values cannot contain more than 10,000 rows",
            ));
        }
        if pk_values.iter().map(|item| item.len()).sum::<usize>() > MAX_PK_COLUMNS {
            return Err(validation_error(
                "pk_values",
                "pk_values contains too many key columns",
            ));
        }
        for item in pk_values {
            for column in item.keys() {
                crate::db::util::quote_ident(column)
                    .map_err(|error| validation_error("pk_values", &error.to_string()))?;
            }
        }
    }
    if !matches!(
        request.csv_encoding.as_str(),
        "utf-8" | "utf-8-sig" | "ascii"
    ) {
        return Err(validation_error(
            "csv_encoding",
            "Input should be 'utf-8', 'utf-8-sig' or 'ascii'",
        ));
    }
    Ok(())
}

fn build_select(request: &ExportRequest) -> Result<String, ApiError> {
    if let Some(sql) = &request.sql {
        let statements = crate::sql::split::split_sql_script(sql, 64 * 1024 * 1024)
            .map_err(|error| ApiError::bad_request(format!("Invalid export query: {error}")))?;
        if statements.len() != 1 {
            return Err(ApiError::bad_request(
                "Export query must contain one SELECT statement",
            ));
        }
        return Ok(statements[0].trim().to_string());
    }
    let Some(table) = &request.table else {
        return Err(ApiError::bad_request("Provide either 'table' or 'sql'"));
    };
    let mut sql = format!(
        "SELECT * FROM {}.{}",
        crate::db::util::quote_ident(&request.database)
            .map_err(crate::api::common::bad_request_display)?,
        crate::db::util::quote_ident(table).map_err(crate::api::common::bad_request_display)?
    );
    if let Some(pk_values) = &request.pk_values {
        let mut conditions = Vec::new();
        for item in pk_values {
            let parts = item
                .iter()
                .map(|(column, value)| {
                    let quoted = crate::db::util::quote_ident(column)
                        .map_err(crate::api::common::bad_request_display)?;
                    if value.is_null() {
                        return Ok(format!("{quoted} IS NULL"));
                    }
                    Ok(format!(
                        "{quoted} = {}",
                        crate::db::util::escape_json_value(value)
                            .expect("JSON primary-key values are escapable")
                    ))
                })
                .collect::<Result<Vec<_>, ApiError>>()?;
            conditions.push(format!("({})", parts.join(" AND ")));
        }
        sql.push_str(&format!(" WHERE {}", conditions.join(" OR ")));
    }
    Ok(sql)
}

fn validate_raw_export_sql(
    sql: &str,
    session: &crate::models::SessionRead,
) -> Result<(), ApiError> {
    let stripped = sql.trim();
    if stripped.contains("/*!") {
        return Err(ApiError::bad_request(
            "Export query must not contain an executable comment",
        ));
    }
    if crate::sql::statement_kind(stripped).as_deref() != Some("SELECT") {
        return Err(ApiError::bad_request(
            "Only SELECT statements are allowed for export",
        ));
    }
    let unwrapped = crate::sql::unwrap_executable_comments(stripped);
    let tokens = crate::sql::tokenize(&unwrapped);
    for (index, token) in tokens.iter().enumerate() {
        if token.kind == crate::sql::TokenKind::Word {
            let upper = token.text.to_ascii_uppercase();
            if upper == "INTO"
                && tokens.get(index + 1).is_some_and(|next| {
                    next.kind == crate::sql::TokenKind::Word
                        && (next.text.eq_ignore_ascii_case("OUTFILE")
                            || next.text.eq_ignore_ascii_case("DUMPFILE"))
                })
            {
                return Err(ApiError::bad_request(
                    "Export query must not write server-side files (INTO OUTFILE / INTO DUMPFILE)",
                ));
            }
            if matches!(upper.as_str(), "LOAD_FILE" | "SLEEP" | "BENCHMARK")
                && tokens
                    .get(index + 1)
                    .is_some_and(|next| next.kind == crate::sql::TokenKind::Symbol('('))
            {
                return Err(ApiError::bad_request("SQL contains disallowed functions"));
            }
        }
    }
    if let Some(scope) = effective_scope(session) {
        for schema in crate::sql::referenced_schemas(stripped) {
            if crate::sql::is_exempt_schema(&schema) {
                continue;
            }
            if !scope.contains(&schema) {
                return Err(ApiError::forbidden(format!(
                    "Database '{schema}' is not in this connection's allowed databases."
                )));
            }
        }
    }
    Ok(())
}

fn sql_string(value: &str) -> String {
    crate::db::util::escape_json_string(value)
}

fn safe_filename_part(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "export".to_string()
    } else {
        sanitized
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use serde_json::json;

    use super::*;

    fn request(value: serde_json::Value) -> ExportRequest {
        serde_json::from_value(value).expect("valid export request")
    }

    fn base_request() -> ExportRequest {
        request(json!({"database": "app", "table": "items"}))
    }

    fn session(
        selected: &[&str],
        managed: bool,
        default_db: Option<&str>,
    ) -> crate::models::SessionRead {
        crate::models::SessionRead {
            id: "session".into(),
            name: "session".into(),
            host: "localhost".into(),
            port: 3306,
            username: "dev".into(),
            default_db: default_db.map(str::to_string),
            query_limit: 100,
            ssl_enabled: false,
            selected_databases: selected.iter().map(|value| value.to_string()).collect(),
            managed_selected_databases: if managed {
                selected.iter().map(|value| value.to_string()).collect()
            } else {
                Vec::new()
            },
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            managed,
            is_default: false,
        }
    }

    #[test]
    fn validate_request_covers_format_and_csv_options() {
        let mut valid = base_request();
        valid.format = "csv".into();
        valid.csv_encoding = "ascii".into();
        assert!(validate_request(&valid).is_ok());
        let mut no_quote = base_request();
        no_quote.format = "csv".into();
        no_quote.csv_quotechar.clear();
        assert!(validate_request(&no_quote).is_ok());
        let mut too_many_keys = base_request();
        too_many_keys.pk_values = Some(
            (0..=MAX_PK_ROWS)
                .map(|index| json!({"id": index}).as_object().expect("object").clone())
                .collect(),
        );
        assert!(validate_request(&too_many_keys).is_err());
        let mut too_many_columns = base_request();
        too_many_columns.pk_values = Some(vec![
            (0..=MAX_PK_COLUMNS)
                .map(|index| (format!("c{index}"), json!(index)))
                .collect(),
        ]);
        assert!(validate_request(&too_many_columns).is_err());

        for (index, mutate) in [
            |request: &mut ExportRequest| request.format = "xml".into(),
            |request: &mut ExportRequest| request.batch_size = 0,
            |request: &mut ExportRequest| request.batch_size = 10_001,
            |request: &mut ExportRequest| request.insert_mode = "many".into(),
            |request: &mut ExportRequest| request.csv_delimiter = "ab".into(),
            |request: &mut ExportRequest| request.csv_quotechar = "ab".into(),
            |request: &mut ExportRequest| request.csv_escapechar = "ab".into(),
            |request: &mut ExportRequest| request.csv_delimiter.clear(),
            |request: &mut ExportRequest| request.csv_lineterminator = "x".into(),
            |request: &mut ExportRequest| {
                request.csv_delimiter = ",".into();
                request.csv_quotechar = ",".into();
            },
            |request: &mut ExportRequest| {
                request.csv_delimiter = ",".into();
                request.csv_escapechar = ",".into();
            },
            |request: &mut ExportRequest| {
                request.sql = Some("SELECT * FROM items".into());
                request.format = "delete".into();
            },
            |request: &mut ExportRequest| {
                request.sql = Some("SELECT * FROM items".into());
                request.format = "delete+insert".into();
            },
            |request: &mut ExportRequest| {
                request.pk_values =
                    Some(vec![json!({"id": 1}).as_object().expect("object").clone()]);
                request.table = None;
                request.sql = Some("SELECT * FROM items".into());
            },
            |request: &mut ExportRequest| request.pk_values = Some(Vec::new()),
            |request: &mut ExportRequest| {
                request.pk_values = Some(vec![serde_json::Map::new()]);
            },
            |request: &mut ExportRequest| {
                request.pk_values = Some(vec![
                    json!({"bad\0column": 1})
                        .as_object()
                        .expect("object")
                        .clone(),
                ]);
            },
            |request: &mut ExportRequest| request.csv_encoding = "utf-16le".into(),
        ]
        .into_iter()
        .enumerate()
        {
            let mut request = base_request();
            mutate(&mut request);
            assert!(validate_request(&request).is_err(), "case {index}");
        }
    }

    #[test]
    fn build_select_covers_sql_table_and_key_forms() {
        let mut request = base_request();
        request.sql = Some(" SELECT * FROM items ".into());
        assert_eq!(build_select(&request).expect("sql"), "SELECT * FROM items");

        request.sql = Some("SELECT 1; SELECT 2".into());
        assert!(build_select(&request).is_err());
        request.sql = Some("SELECT 'unterminated".into());
        assert!(build_select(&request).is_err());
        request.sql = None;
        request.table = None;
        assert!(build_select(&request).is_err());

        request.table = Some("bad\0table".into());
        assert!(build_select(&request).is_err());
        request.table = Some("items".into());
        request.database = "bad\0database".into();
        assert!(build_select(&request).is_err());

        request.database = "app".into();
        request.pk_values = Some(vec![
            json!({"id": null}).as_object().expect("object").clone(),
            json!({"id": 7, "name": "x"})
                .as_object()
                .expect("object")
                .clone(),
        ]);
        let sql = build_select(&request).expect("keys");
        assert!(sql.contains("`id` IS NULL"), "{sql}");
        assert!(sql.contains("`id` = 7"), "{sql}");
        assert!(sql.contains("`name` = 'x'"), "{sql}");

        request.pk_values = Some(vec![
            json!({"bad\0column": 1})
                .as_object()
                .expect("object")
                .clone(),
        ]);
        assert!(build_select(&request).is_err());
    }

    #[test]
    fn raw_export_sql_rejects_executable_files_and_functions() {
        let open = session(&[], false, None);
        assert!(validate_raw_export_sql("SELECT * FROM items", &open).is_ok());
        for sql in [
            "/*!50000 SELECT * FROM items */",
            "UPDATE items SET id=1",
            "SELECT * FROM items INTO OUTFILE '/tmp/x'",
            "SELECT * FROM items INTO DUMPFILE '/tmp/x'",
            "SELECT LOAD_FILE('/etc/passwd')",
            "SELECT SLEEP(1)",
            "SELECT BENCHMARK(1, 1)",
        ] {
            assert!(validate_raw_export_sql(sql, &open).is_err(), "{sql}");
        }
        assert!(validate_raw_export_sql("SELECT SLEEP FROM items", &open).is_ok());
        assert!(validate_raw_export_sql("SELECT 1 INTO @x", &open).is_ok());

        let scoped = session(&["app"], false, Some("app"));
        assert!(validate_raw_export_sql("SELECT * FROM app.items", &scoped).is_ok());
        assert!(
            validate_raw_export_sql("SELECT * FROM information_schema.tables", &scoped).is_ok()
        );
        assert!(validate_raw_export_sql("SELECT * FROM other.items", &scoped).is_err());
    }

    #[test]
    fn filename_parts_are_sanitized_and_never_empty() {
        assert_eq!(safe_filename_part("app.items-1"), "app.items-1");
        assert_eq!(safe_filename_part("app/items name"), "app_items_name");
        assert_eq!(safe_filename_part(""), "export");
        assert_eq!(safe_filename_part("!!!"), "___");
        assert_eq!(sql_string("O'Brien"), "'O''Brien'");
    }

    #[test]
    fn csv_writer_quotes_escapes_and_terminates_fields() {
        let mut request = base_request();
        request.csv_delimiter = ",".into();
        request.csv_quotechar = "\"".into();
        request.csv_escapechar = "\"".into();
        request.csv_lineterminator = "\n".into();
        let writer = CsvWriter::new(&request);
        assert_eq!(writer.render("plain"), "\"plain\"");
        assert_eq!(writer.render("a\"b"), "\"a\"\"b\"");
        assert_eq!(writer.render("a,b"), "\"a,b\"");

        request.csv_escapechar = "\\".into();
        let writer = CsvWriter::new(&request);
        assert_eq!(writer.render("a\"b"), "\"a\\\"b\"");
        assert_eq!(writer.render("a\\b"), "\"a\\\\b\"");

        request.csv_quotechar = String::new();
        let writer = CsvWriter::new(&request);
        assert_eq!(writer.render("a,b"), "a\\,b");
        assert_eq!(writer.render("a\\b"), "a\\\\b");
        assert_eq!(writer.render("a\nb"), "a\\\nb");
        assert_eq!(writer.render("plain"), "plain");

        request.csv_escapechar = String::new();
        let writer = CsvWriter::new(&request);
        assert_eq!(writer.render("a,b"), "a\\,b");
    }

    #[test]
    fn csv_fields_neutralize_spreadsheet_formulas_only() {
        assert_eq!(neutralize_csv(""), "");
        assert_eq!(neutralize_csv("plain"), "plain");
        assert_eq!(neutralize_csv("=1+1"), "'=1+1");
        assert_eq!(neutralize_csv("+42"), "+42");
        assert_eq!(neutralize_csv("-42.5"), "-42.5");
        assert_eq!(neutralize_csv("-INF"), "-INF");
        assert_eq!(neutralize_csv("+inf"), "+inf");
        assert_eq!(neutralize_csv("+INF"), "+INF");
        assert_eq!(neutralize_csv("+nan"), "+nan");
        assert_eq!(neutralize_csv("NaN"), "NaN");
        assert_eq!(neutralize_csv("@cmd"), "'@cmd");
        assert_eq!(neutralize_csv("\tvalue"), "'\tvalue");
        assert_eq!(neutralize_csv("\rvalue"), "'\rvalue");
        assert_eq!(neutralize_csv("-=cmd"), "'-=cmd");
    }

    #[tokio::test]
    async fn buffers_flush_with_encoding_and_disconnect_errors() {
        let (sender, mut receiver) = mpsc::channel(8);
        let mut request = base_request();
        request.format = "csv".into();
        request.csv_encoding = "ascii".into();
        let csv = CsvWriter::new(&request);
        let mut buffer = "héllo".to_string();
        flush_buffer(&mut buffer, &request, &sender, &csv)
            .await
            .unwrap();
        assert!(buffer.is_empty());
        let sent = receiver.recv().await.unwrap().unwrap();
        assert_eq!(&sent[..], b"h?llo");

        let mut buffer = String::new();
        flush_buffer(&mut buffer, &request, &sender, &csv)
            .await
            .unwrap();
        assert!(receiver.try_recv().is_err());

        let mut buffer = "text".to_string();
        send_text(&sender, "header").await.unwrap();
        flush_buffer(&mut buffer, &request, &sender, &csv)
            .await
            .unwrap();
        assert_eq!(&receiver.recv().await.unwrap().unwrap()[..], b"header");
        assert_eq!(&receiver.recv().await.unwrap().unwrap()[..], b"text");

        // A non-CSV export keeps Unicode unchanged.
        request.format = "insert".into();
        let mut buffer = "héllo".to_string();
        flush_buffer(&mut buffer, &request, &sender, &csv)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&receiver.recv().await.unwrap().unwrap()),
            "héllo"
        );

        drop(receiver);
        assert!(send_bytes(&sender, Bytes::from_static(b"x")).await.is_err());
        assert!(send_text(&sender, "x").await.is_err());
    }

    #[tokio::test]
    async fn deadline_helper_reports_timeouts_and_mysql_errors() {
        let okay = run_with_deadline(
            async { Ok::<_, mysql_async::Error>(7) },
            Instant::now() + Duration::from_secs(1),
            0,
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(okay, 7);

        let zero = run_with_deadline(
            async { Ok::<_, mysql_async::Error>(1) },
            Instant::now(),
            3,
            Duration::from_secs(2),
        )
        .await;
        match zero {
            Err(ExportError::Timeout(message)) => {
                assert!(message.contains("2-second"), "{message}");
                assert!(message.contains("after 3 rows"), "{message}");
            }
            other => panic!("expected timeout, got {other:?}"),
        }

        let pending = run_with_deadline(
            std::future::pending::<mysql_async::Result<()>>(),
            Instant::now() + Duration::from_millis(5),
            0,
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(pending, Err(ExportError::Timeout(_))));

        let failed = run_with_deadline(
            async {
                Err::<(), _>(mysql_async::Error::Other(Box::new(std::io::Error::other(
                    "boom",
                ))))
            },
            Instant::now() + Duration::from_secs(1),
            0,
            Duration::from_secs(1),
        )
        .await;
        let message = match failed {
            Err(ExportError::Other(message)) => message,
            other => panic!("expected mysql error, got {other:?}"),
        };
        assert!(message.contains("boom"));
    }

    #[test]
    fn batch_inserts_and_short_export_error_messages() {
        let mut buffer = String::new();
        append_batch_insert(
            &mut buffer,
            "`t`",
            "`a`, `b`",
            &["1, 'x'".into(), "2, 'y'".into()],
        );
        assert_eq!(
            buffer,
            "INSERT INTO `t` (`a`, `b`) VALUES\n(1, 'x'),\n(2, 'y');\n"
        );
        assert_eq!(busy_export().status, StatusCode::SERVICE_UNAVAILABLE);
        let export_error = ExportError::Other("bad".into());
        assert!(format!("{export_error:?}").contains("Other"));
    }

    #[test]
    fn csv_cells_render_null_and_zero_dates_as_empty() {
        let column = mysql_async::Column::new(mysql_async::consts::ColumnType::MYSQL_TYPE_DATE);
        assert_eq!(csv_cell(&MyValue::NULL, &column), "");
        assert_eq!(csv_cell(&MyValue::Date(0, 1, 1, 0, 0, 0, 0), &column), "");
        assert_eq!(csv_cell(&MyValue::Int(2), &column), "2");
    }
}
