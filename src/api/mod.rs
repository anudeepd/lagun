//! HTTP routes and static application shell.

pub mod admin;
pub mod common;
pub mod config;
pub mod export;
pub mod import;
pub mod presence;
pub mod query;
pub mod rows;
pub mod schema;
pub mod scripts;
pub mod sessions;
pub mod table_ops;

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{StatusCode, header};
use axum::middleware as axum_middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde_json::json;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::SizeAbove;
use tower_http::cors::{Any, CorsLayer};

use crate::error::{ApiError, Detail};
use crate::middleware;
use crate::state::AppState;

#[derive(RustEmbed)]
#[folder = "static/"]
struct Assets;

pub fn router(state: Arc<AppState>) -> Router {
    let mut router = Router::new()
        .route(
            "/api/v1/sessions",
            get(sessions::list_sessions).post(sessions::create_session),
        )
        .route(
            "/api/v1/sessions/probe",
            post(sessions::probe_connection),
        )
        .route(
            "/api/v1/sessions/{session_id}",
            get(sessions::get_session)
                .put(sessions::update_session)
                .delete(sessions::delete_session),
        )
        .route(
            "/api/v1/sessions/{session_id}/test",
            post(sessions::test_session),
        )
        .route(
            "/api/v1/sessions/{session_id}/query",
            post(query::execute_query).delete(query::kill_session_queries),
        )
        .route(
            "/api/v1/sessions/{session_id}/query/{execution_id}",
            axum::routing::delete(query::kill_query),
        )
        .route(
            "/api/v1/sessions/{session_id}/query/script/validate",
            post(scripts::validate_script),
        )
        .route(
            "/api/v1/sessions/{session_id}/query/script",
            post(scripts::execute_script),
        )
        .route(
            "/api/v1/sessions/{session_id}/query/script/sequential",
            post(scripts::execute_sequential),
        )
        .route(
            "/api/v1/sessions/{session_id}/query/script/{execution_id}",
            axum::routing::delete(scripts::kill_script),
        )
        .route(
            "/api/v1/sessions/{session_id}/import/preview",
            post(import::import_preview).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/sessions/{session_id}/import",
            post(import::import_data).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/sessions/{session_id}/export",
            post(export::export_data),
        )
        .route(
            "/api/v1/sessions/{session_id}/export/download",
            post(export::download_export),
        )
        .route(
            "/api/v1/sessions/{session_id}/cell-update",
            post(rows::cell_update),
        )
        .route(
            "/api/v1/sessions/{session_id}/row-update",
            post(rows::row_update),
        )
        .route(
            "/api/v1/sessions/{session_id}/row-insert",
            post(rows::row_insert),
        )
        .route(
            "/api/v1/sessions/{session_id}/rows",
            axum::routing::delete(rows::row_delete),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases",
            get(schema::list_databases),
        )
        .route(
            "/api/v1/sessions/{session_id}/tables",
            get(schema::list_tables_for_databases),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables",
            get(schema::list_tables).post(table_ops::create_table),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}",
            axum::routing::delete(table_ops::drop_table),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}/columns",
            get(schema::list_columns).post(table_ops::add_column),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}/columns/{column}",
            axum::routing::put(table_ops::modify_column).delete(table_ops::drop_column),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}/row-key",
            get(schema::get_row_key),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}/indexes",
            get(schema::list_indexes).post(table_ops::create_index),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}/indexes/{index_name}",
            axum::routing::delete(table_ops::drop_index),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}/primary-key",
            post(table_ops::set_primary_key).delete(table_ops::drop_primary_key),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}/analyze",
            post(table_ops::analyze_table),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}/truncate",
            post(table_ops::truncate_table),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/functions",
            get(schema::list_functions),
        )
        .route(
            "/api/v1/sessions/{session_id}/databases/{database}/tables/{table}/create_sql",
            get(schema::get_create_sql),
        )
        .route("/api/v1/config/server", get(config::server_config))
        .route("/api/v1/config/export", post(config::export_config))
        .route(
            "/api/v1/config/import",
            post(config::import_config).layer(DefaultBodyLimit::max(6 * 1024 * 1024)),
        )
        .route("/api/v1/presence", post(presence::update_presence))
        .route(
            "/api/v1/presence/{client_id}",
            axum::routing::delete(presence::delete_presence),
        )
        .route("/api/v1/admin/overview", get(admin::overview))
        .route("/api/v1/admin/connections", get(admin::connections))
        .route(
            "/api/v1/admin/users",
            get(admin::users).post(admin::add_user),
        )
        .route(
            "/api/v1/admin/users/{username}",
            axum::routing::delete(admin::remove_user),
        )
        .route("/api/v1/admin/activity", get(admin::activity))
        .route("/api/v1/admin/queries", get(admin::queries))
        .route("/api/v1/admin/presence", get(admin::presence))
        .route("/api/v1/admin/retention", get(admin::retention))
        .route("/api/v1/admin/retention/purge", post(admin::purge))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/favicon.svg", get(favicon))
        .route("/THIRD_PARTY_LICENSES.txt", get(third_party_licenses))
        .fallback(static_handler)
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(state.clone())
        .layer(axum_middleware::from_fn_with_state(
            state.clone(),
            middleware::audit_middleware,
        ))
        .layer(axum_middleware::from_fn(middleware::cross_site))
        .layer(axum_middleware::from_fn(middleware::security_headers))
        .layer(axum_middleware::from_fn(middleware::request_id))
        .layer(CompressionLayer::new().compress_when(SizeAbove::new(1024)));
    if std::env::var_os("LAGUN_DEV").is_some() {
        router = router.layer(
            CorsLayer::new()
                .allow_origin([
                    "http://localhost:5173".parse().expect("valid origin"),
                    "http://127.0.0.1:5173".parse().expect("valid origin"),
                ])
                .allow_credentials(true)
                .allow_methods(Any)
                .allow_headers(Any),
        );
    }
    router
}

pub fn json_detail(message: impl Into<String>) -> Detail {
    Detail::Text(message.into())
}

pub fn validation_error(field: &str, message: &str) -> ApiError {
    validation_issue(field, "value_error", message, serde_json::Value::Null, None)
}

pub fn validation_issue(
    field: &str,
    kind: &str,
    message: &str,
    input: serde_json::Value,
    ctx: Option<serde_json::Value>,
) -> ApiError {
    let mut issue = json!({
        "type": kind,
        "loc": ["body", field],
        "msg": message,
        "input": input,
    });
    if let Some(ctx) = ctx {
        issue["ctx"] = ctx;
    }
    ApiError::unprocessable(Detail::Json(json!([issue])))
}

async fn healthz() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

async fn readyz(State(state): State<Arc<AppState>>) -> Response {
    if state.is_ready() {
        Json(json!({ "status": "ready" })).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "starting" })),
        )
            .into_response()
    }
}

async fn favicon(State(state): State<Arc<AppState>>) -> Response {
    serve_asset(&state, "favicon.svg", "image/svg+xml", false)
        .unwrap_or_else(|| ApiError::not_found("Not found").into_response())
}

async fn third_party_licenses(State(state): State<Arc<AppState>>) -> Response {
    serve_asset(
        &state,
        "THIRD_PARTY_LICENSES.txt",
        "text/plain; charset=utf-8",
        false,
    )
    .unwrap_or_else(|| ApiError::not_found("Not found").into_response())
}

async fn static_handler(State(state): State<Arc<AppState>>, uri: axum::http::Uri) -> Response {
    let path = uri.path().trim_start_matches('/').to_string();
    if path.starts_with("api/") {
        return ApiError::not_found("Not found").into_response();
    }
    let requested = if path.is_empty() {
        "index.html".to_string()
    } else {
        path
    };
    if let Some(response) = serve_asset(
        &state,
        &requested,
        mime_for(&requested),
        requested.starts_with("assets/"),
    ) {
        return response;
    }
    // SPA fallback: any client route renders the shell.
    match serve_asset(&state, "index.html", "text/html; charset=utf-8", false) {
        Some(mut response) => {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static(middleware::SHELL_CACHE),
            );
            response
        }
        None => (
            StatusCode::OK,
            "Frontend not built. Run: cd frontend && npm run build",
        )
            .into_response(),
    }
}

fn serve_asset(state: &AppState, path: &str, mime: &str, hashed: bool) -> Option<Response> {
    let body = if let Some(directory) = &state.config.static_dir {
        let root = std::fs::canonicalize(directory).ok()?;
        let candidate = std::fs::canonicalize(root.join(path)).ok()?;
        if !candidate.starts_with(&root) || !candidate.is_file() {
            return None;
        }
        std::fs::read(candidate).ok()?
    } else {
        Assets::get(path)?.data.into_owned()
    };
    let mut response = Body::from(body).into_response();
    if let Ok(value) = header::HeaderValue::from_str(mime) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    if hashed {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static(middleware::HASHED_ASSET_CACHE),
        );
    }
    Some(response)
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or_default() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "map" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
