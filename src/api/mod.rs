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
use axum::http::{HeaderName, Method, StatusCode, header};
use axum::middleware as axum_middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::SizeAbove;
use tower_http::cors::CorsLayer;

use crate::error::{ApiError, Detail};
use crate::middleware;
use crate::state::AppState;

#[cfg_attr(coverage_nightly, coverage(off))]
mod assets {
    use rust_embed::RustEmbed;

    #[derive(RustEmbed)]
    #[folder = "static/"]
    pub(super) struct Assets;
}

use assets::Assets;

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
        .layer(axum_middleware::from_fn_with_state(
            state.clone(),
            middleware::cross_site,
        ))
        .layer(axum_middleware::from_fn(middleware::security_headers))
        .layer(CompressionLayer::new().compress_when(SizeAbove::new(1024)));
    #[cfg(feature = "ldap")]
    if let Some(auth) = state.ldap_auth.clone() {
        router = router
            .layer(axum_middleware::from_fn_with_state(
                auth,
                ldapgate::middleware,
            ))
            .layer(axum_middleware::from_fn(
                middleware::normalize_permissions_policy,
            ));
    }
    router = router.layer(axum_middleware::from_fn(middleware::request_id));
    if state.config.dev {
        router = router.layer(
            CorsLayer::new()
                .allow_origin([
                    "http://localhost:5173".parse().expect("valid origin"),
                    "http://127.0.0.1:5173".parse().expect("valid origin"),
                ])
                .allow_credentials(true)
                .allow_methods([
                    Method::GET,
                    Method::HEAD,
                    Method::OPTIONS,
                    Method::POST,
                    Method::PUT,
                    Method::PATCH,
                    Method::DELETE,
                ])
                .allow_headers([
                    header::ACCEPT,
                    header::AUTHORIZATION,
                    header::CONTENT_TYPE,
                    header::ORIGIN,
                    HeaderName::from_static("x-requested-with"),
                    HeaderName::from_static("x-forwarded-user"),
                ]),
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
    ready_response(state.is_ready())
}

fn ready_response(ready: bool) -> Response {
    if ready {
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
        .await
        .unwrap_or_else(|| ApiError::not_found("Not found").into_response())
}

async fn third_party_licenses(State(state): State<Arc<AppState>>) -> Response {
    serve_asset(
        &state,
        "THIRD_PARTY_LICENSES.txt",
        "text/plain; charset=utf-8",
        false,
    )
    .await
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
    )
    .await
    {
        return response;
    }
    // SPA fallback: any client route renders the shell.
    match serve_asset(&state, "index.html", "text/html; charset=utf-8", false).await {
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

async fn static_asset(directory: &std::path::Path, path: &str) -> Option<Vec<u8>> {
    let directory = directory.to_path_buf();
    let path = path.to_string();
    tokio::task::spawn_blocking(move || static_asset_blocking(&directory, &path))
        .await
        .ok()
        .flatten()
}

fn static_asset_blocking(directory: &std::path::Path, path: &str) -> Option<Vec<u8>> {
    let root = std::fs::canonicalize(directory).ok()?;
    let candidate = std::fs::canonicalize(root.join(path)).ok()?;
    if !candidate.starts_with(&root) || !candidate.is_file() {
        return None;
    }
    std::fs::read(candidate).ok()
}

async fn serve_asset(
    state: &AppState,
    path: &str,
    mime: &'static str,
    hashed: bool,
) -> Option<Response> {
    let body = if let Some(directory) = &state.config.static_dir {
        static_asset(directory, path).await?
    } else {
        Assets::get(path)?.data.into_owned()
    };
    let mut response = Body::from(body).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[test]
    fn mime_types_cover_static_assets() {
        for (path, mime) in [
            ("index.html", "text/html; charset=utf-8"),
            ("app.js", "text/javascript; charset=utf-8"),
            ("app.mjs", "text/javascript; charset=utf-8"),
            ("app.css", "text/css; charset=utf-8"),
            ("data.json", "application/json"),
            ("icon.svg", "image/svg+xml"),
            ("image.png", "image/png"),
            ("image.jpg", "image/jpeg"),
            ("image.jpeg", "image/jpeg"),
            ("image.gif", "image/gif"),
            ("image.webp", "image/webp"),
            ("favicon.ico", "image/x-icon"),
            ("font.woff", "font/woff"),
            ("font.woff2", "font/woff2"),
            ("font.ttf", "font/ttf"),
            ("bundle.map", "application/json"),
            ("license.txt", "text/plain; charset=utf-8"),
            ("blob.bin", "application/octet-stream"),
            ("no-extension", "application/octet-stream"),
        ] {
            assert_eq!(mime_for(path), mime, "{path}");
        }
    }

    #[tokio::test]
    async fn validation_errors_have_structured_details() {
        let error = validation_error("name", "too short");
        assert_eq!(error.status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        let response = error.into_response();
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["detail"][0]["loc"],
            serde_json::json!(["body", "name"])
        );
        assert_eq!(body["detail"][0]["msg"], "too short");
        assert!(body["detail"][0].get("ctx").is_none());

        let error = validation_issue(
            "port",
            "greater_than_equal",
            "bad",
            json!(0),
            Some(json!({"ge": 1})),
        );
        let response = error.into_response();
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["detail"][0]["input"], 0);
        assert_eq!(body["detail"][0]["ctx"]["ge"], 1);

        let detail = json_detail("text");
        let text = match detail {
            Detail::Text(text) => text,
            Detail::Json(_) => panic!("expected text detail"),
        };
        assert_eq!(text, "text");
    }

    #[tokio::test]
    async fn readiness_and_static_assets_cover_fallbacks() {
        assert_eq!(ready_response(true).status(), StatusCode::OK);
        assert_eq!(
            ready_response(false).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("static");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("index.html"), b"shell").unwrap();
        std::fs::create_dir(root.join("subdir")).unwrap();
        std::fs::write(directory.path().join("outside.txt"), b"outside").unwrap();
        assert_eq!(
            static_asset(&root, "index.html").await,
            Some(b"shell".to_vec())
        );
        assert!(static_asset(&root, "missing.html").await.is_none());
        assert!(static_asset(&root, "subdir").await.is_none());
        assert!(static_asset(&root, "../outside.txt").await.is_none());
    }
}
