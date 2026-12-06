//! Schema browsing endpoints.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, RawQuery, State};
use serde_json::Value;

use crate::auth::Identity;
use crate::db::row_key::{ROW_KEY_SQL, select_row_key};
use crate::error::ApiError;
use crate::models::{ColumnInfo, CreateSqlResult, IndexInfo, RowKeyInfo, TableInfo};
use crate::state::{AppState, filter_databases, require_db_scope};

use super::common::{cell_i64, cell_string, cell_string_required, open_session, rows};
use super::validation_error;

const MAX_BATCH_SCHEMAS: usize = 256;

pub async fn list_databases(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
) -> Result<Json<Vec<String>>, ApiError> {
    let opened = open_session(&state, &session_id, identity.username.as_deref(), None).await?;
    let mut lease = opened.lease;
    let result = rows(&state, &mut lease, "SHOW DATABASES").await?;
    let databases: Vec<String> = result
        .into_iter()
        .filter_map(|row| cell_string(row.first()))
        .filter(|name| {
            !crate::db::util::SYSTEM_DBS
                .iter()
                .any(|system| system.eq_ignore_ascii_case(name))
        })
        .collect();
    Ok(Json(filter_databases(&opened.session, databases)))
}

pub async fn list_tables_for_databases(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Json<BTreeMap<String, Vec<TableInfo>>>, ApiError> {
    let requested = parse_databases(raw.as_deref())?;
    let opened = open_session(&state, &session_id, identity.username.as_deref(), None).await?;
    for database in &requested {
        require_db_scope(&opened.session, Some(database))?;
    }
    let mut lease = opened.lease;
    let grouped = fetch_tables(&state, &mut lease, &requested).await?;
    Ok(Json(grouped))
}

pub async fn list_tables(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database)): Path<(String, String)>,
) -> Result<Json<Vec<TableInfo>>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let mut grouped = fetch_tables(&state, &mut lease, std::slice::from_ref(&database)).await?;
    Ok(Json(grouped.remove(&database).unwrap_or_default()))
}

async fn fetch_tables(
    state: &Arc<AppState>,
    lease: &mut crate::db::pool::Lease,
    schemas: &[String],
) -> Result<BTreeMap<String, Vec<TableInfo>>, ApiError> {
    let in_list = schemas
        .iter()
        .map(|schema| crate::db::util::escape_json_string(schema))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE, ENGINE, TABLE_ROWS, DATA_LENGTH, TABLE_COMMENT \
         FROM information_schema.TABLES WHERE TABLE_SCHEMA IN ({in_list}) \
         ORDER BY TABLE_SCHEMA, TABLE_NAME"
    );
    let result = rows(state, lease, &sql).await?;
    Ok(group_table_rows(schemas, result))
}

fn group_table_rows(
    schemas: &[String],
    result: Vec<Vec<Value>>,
) -> BTreeMap<String, Vec<TableInfo>> {
    let mut grouped: BTreeMap<String, Vec<TableInfo>> = schemas
        .iter()
        .map(|schema| (schema.clone(), Vec::new()))
        .collect();
    for row in result {
        let Some(schema) = cell_string(row.first()) else {
            continue;
        };
        let table = TableInfo {
            name: cell_string_required(row.get(1)),
            table_type: cell_string_required(row.get(2)),
            engine: cell_string(row.get(3)),
            row_count: cell_i64(row.get(4)),
            data_length: cell_i64(row.get(5)),
            comment: cell_string(row.get(6)).unwrap_or_default(),
        };
        grouped.entry(schema).or_default().push(table);
    }
    grouped
}

pub async fn list_columns(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
) -> Result<Json<Vec<ColumnInfo>>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let sql = format!(
        "SELECT COLUMN_NAME, DATA_TYPE, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, COLUMN_KEY, EXTRA, COLUMN_COMMENT \
         FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} \
         ORDER BY ORDINAL_POSITION",
        sql_string(&database),
        sql_string(&table)
    );
    let result = rows(&state, &mut lease, &sql).await?;
    Ok(Json(
        result
            .into_iter()
            .map(|row| ColumnInfo {
                name: cell_string_required(row.first()),
                data_type: cell_string_required(row.get(1)),
                column_type: cell_string_required(row.get(2)),
                is_nullable: cell_string(row.get(3)).as_deref() == Some("YES"),
                column_default: cell_string(row.get(4)),
                is_primary_key: cell_string(row.get(5)).as_deref() == Some("PRI"),
                is_auto_increment: cell_string(row.get(6))
                    .is_some_and(|extra| extra.to_lowercase().contains("auto_increment")),
                extra: cell_string(row.get(6)).unwrap_or_default(),
                comment: cell_string(row.get(7)).unwrap_or_default(),
            })
            .collect(),
    ))
}

pub async fn get_row_key(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
) -> Result<Json<RowKeyInfo>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let sql = ROW_KEY_SQL
        .replace("{database}", &sql_string(&database))
        .replace("{table}", &sql_string(&table));
    let result = rows(&state, &mut lease, &sql).await?;
    match select_row_key(&result) {
        Some(key) => Ok(Json(RowKeyInfo {
            columns: key.columns,
            kind: Some(key.kind),
        })),
        None => Ok(Json(RowKeyInfo {
            columns: Vec::new(),
            kind: None,
        })),
    }
}

pub async fn list_indexes(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
) -> Result<Json<Vec<IndexInfo>>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let sql = format!(
        "SELECT INDEX_NAME, COLUMN_NAME, NON_UNIQUE, INDEX_TYPE \
         FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} \
         ORDER BY INDEX_NAME, SEQ_IN_INDEX",
        sql_string(&database),
        sql_string(&table)
    );
    let result = rows(&state, &mut lease, &sql).await?;
    Ok(Json(merge_index_rows(result)))
}

fn merge_index_rows(result: Vec<Vec<Value>>) -> Vec<IndexInfo> {
    let mut indexes: Vec<IndexInfo> = Vec::new();
    for row in result {
        let Some(name) = cell_string(row.first()) else {
            continue;
        };
        let column = cell_string(row.get(1));
        let unique = cell_i64(row.get(2)).unwrap_or(0) == 0;
        let index_type = cell_string_required(row.get(3));
        if let Some(index) = indexes.iter_mut().find(|index| index.name == name) {
            if let Some(column) = column {
                index.columns.push(column);
            }
        } else {
            indexes.push(IndexInfo {
                name,
                columns: column.into_iter().collect(),
                is_unique: unique,
                index_type,
            });
        }
    }
    indexes
}

pub async fn list_functions(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database)): Path<(String, String)>,
) -> Result<Json<Vec<String>>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let sql = format!(
        "SELECT ROUTINE_NAME FROM information_schema.ROUTINES \
         WHERE ROUTINE_SCHEMA = {} AND ROUTINE_TYPE = 'FUNCTION' ORDER BY ROUTINE_NAME",
        sql_string(&database)
    );
    let result = rows(&state, &mut lease, &sql).await?;
    Ok(Json(function_names(result)))
}

fn function_names(result: Vec<Vec<Value>>) -> Vec<String> {
    result
        .into_iter()
        .filter_map(|row| cell_string(row.first()))
        .collect()
}

pub async fn get_create_sql(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path((session_id, database, table)): Path<(String, String, String)>,
) -> Result<Json<CreateSqlResult>, ApiError> {
    let opened = open_session(
        &state,
        &session_id,
        identity.username.as_deref(),
        Some(&database),
    )
    .await?;
    let mut lease = opened.lease;
    let sql = format!(
        "SHOW CREATE TABLE {}.{}",
        super::common::quote_ident(&database)?,
        super::common::quote_ident(&table)?
    );
    let result = rows(&state, &mut lease, &sql).await?;
    let create_sql = result
        .first()
        .and_then(|row| row.get(1))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    Ok(Json(CreateSqlResult { create_sql }))
}

fn parse_databases(raw: Option<&str>) -> Result<Vec<String>, ApiError> {
    let Some(raw) = raw else {
        return Err(validation_error("databases", "Field required"));
    };
    let mut requested: Vec<String> = Vec::new();
    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        if key == "databases" && !value.is_empty() && !requested.contains(&value.to_string()) {
            requested.push(value.to_string());
        }
    }
    if requested.is_empty() {
        return Err(ApiError::unprocessable("No databases requested"));
    }
    if requested.len() > MAX_BATCH_SCHEMAS {
        return Err(validation_error(
            "databases",
            &format!("List should have at most {MAX_BATCH_SCHEMAS} items"),
        ));
    }
    Ok(requested)
}

fn sql_string(value: &str) -> String {
    crate::db::util::escape_json_string(value)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn parse_databases_requires_and_deduplicates_values() {
        assert!(parse_databases(None).is_err());
        assert!(parse_databases(Some("")).is_err());
        assert!(parse_databases(Some("other=1")).is_err());
        assert!(parse_databases(Some("databases=&databases=")).is_err());

        let parsed = parse_databases(Some("databases=a&databases=b&databases=a")).unwrap();
        assert_eq!(parsed, vec!["a", "b"]);
        let parsed = parse_databases(Some("databases=a%20b")).unwrap();
        assert_eq!(parsed, vec!["a b"]);

        let too_many = (0..=MAX_BATCH_SCHEMAS)
            .map(|index| format!("databases=db{index}"))
            .collect::<Vec<_>>()
            .join("&");
        let error = parse_databases(Some(&too_many)).unwrap_err();
        assert_eq!(error.status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn sql_string_quotes_values() {
        assert_eq!(sql_string("plain"), "'plain'");
        assert_eq!(sql_string("O'Brien"), "'O''Brien'");
    }

    #[test]
    fn table_index_and_function_rows_skip_null_cells() {
        let schemas = vec!["app".to_string()];
        let tables = group_table_rows(
            &schemas,
            vec![
                vec![Value::Null],
                vec![
                    serde_json::json!("app"),
                    serde_json::json!("items"),
                    serde_json::json!("BASE TABLE"),
                    Value::Null,
                    serde_json::json!(1),
                    serde_json::json!(2),
                    Value::Null,
                ],
            ],
        );
        assert_eq!(tables["app"].len(), 1);
        assert_eq!(tables["app"][0].name, "items");
        assert_eq!(tables["app"][0].engine, None);
        assert_eq!(tables["app"][0].comment, "");

        let indexes = merge_index_rows(vec![
            vec![Value::Null],
            vec![
                serde_json::json!("idx"),
                Value::Null,
                serde_json::json!(1),
                serde_json::json!("BTREE"),
            ],
            vec![
                serde_json::json!("idx"),
                serde_json::json!("b"),
                serde_json::json!(0),
                serde_json::json!("BTREE"),
            ],
            vec![
                serde_json::json!("other"),
                serde_json::json!("c"),
                serde_json::json!(0),
                serde_json::json!("BTREE"),
            ],
        ]);
        assert_eq!(indexes.len(), 2);
        assert_eq!(indexes[0].columns, vec!["b"]);
        assert!(!indexes[0].is_unique);
        assert_eq!(indexes[1].columns, vec!["c"]);

        let names = function_names(vec![vec![Value::Null], vec![serde_json::json!("f")]]);
        assert_eq!(names, vec!["f"]);
    }
}
