//! Saved-connection CRUD and connection probes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{ConnectInfo, Extension, Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Error as MyError, IoError};

use crate::auth::Identity;
use crate::db::net::require_host_allowed;
use crate::db::pool::probe_opts;
use crate::db::util::SYSTEM_DBS;
use crate::error::ApiError;
use crate::models::{ProbeRequest, SessionCreate, SessionRead, SessionUpdate, TestResult};
use crate::state::{AppState, filter_databases, outside_ceiling};

use super::{validation_error, validation_issue};

const PROBE_RATE_LIMIT: usize = 60;
const PROBE_WINDOW: Duration = Duration::from_secs(60);
const PROBE_WINDOW_MAX_CALLERS: usize = 1024;

pub async fn list_sessions(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<Vec<SessionRead>>, ApiError> {
    let sessions = match identity.username.as_deref() {
        Some(username) => state.store.list_sessions_for_user(username).await?,
        None => state.store.list_sessions().await?,
    };
    Ok(Json(sessions))
}

pub async fn create_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Json(data): Json<SessionCreate>,
) -> Result<impl IntoResponse, ApiError> {
    validate_create(&data, state.config.query_max_result_rows)?;
    require_host_allowed(&state.config, &data.host)?;
    let session = state
        .store
        .create_session(&data, identity.username.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(session)))
}

pub async fn get_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
) -> Result<Json<SessionRead>, ApiError> {
    let session = state
        .store
        .get_session(&session_id, identity.username.as_deref())
        .await?
        .ok_or_else(|| ApiError::not_found("Session not found"))?;
    Ok(Json(session))
}

pub async fn update_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    Json(data): Json<SessionUpdate>,
) -> Result<Json<SessionRead>, ApiError> {
    let session = state
        .store
        .get_session(&session_id, identity.username.as_deref())
        .await?
        .ok_or_else(|| ApiError::not_found("Session not found"))?;
    validate_update(&data, state.config.query_max_result_rows)?;
    if let Some(host) = &data.host {
        require_host_allowed(&state.config, host)?;
    }
    if session.managed {
        for (field, sent) in [
            ("name", data.name.is_some()),
            ("host", data.host.is_some()),
            ("port", data.port.is_some()),
            ("username", data.username.is_some()),
            ("password", data.password.is_some()),
            ("default_db", data.default_db.is_some()),
            ("query_limit", data.query_limit.is_some()),
            ("ssl_enabled", data.ssl_enabled.is_some()),
        ] {
            if sent {
                return Err(ApiError::forbidden(format!(
                    "Field '{field}' is locked: managed in connections.yaml — ask an admin to change."
                )));
            }
        }
        if let Some(selected) = &data.selected_databases {
            let extra = outside_ceiling(&session, selected);
            if !extra.is_empty() {
                let mut sorted = extra;
                sorted.sort();
                return Err(ApiError::forbidden(format!(
                    "Selected databases must stay within the administrator's allowed list: {}.",
                    sorted.join(", ")
                )));
            }
        }
    }
    let credentials_changed = data.host.is_some()
        || data.port.is_some()
        || data.username.is_some()
        || data.password.is_some()
        || data.default_db.is_some()
        || data.ssl_enabled.is_some();
    if credentials_changed {
        state.pools.close_pool(&session_id).await;
    }
    let updated = state
        .store
        .update_session(
            &session_id,
            &data,
            identity.username.as_deref(),
            data.password.as_deref(),
        )
        .await?
        .ok_or_else(|| ApiError::not_found("Session not found"))?;
    Ok(Json(updated))
}

pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    if let Some(username) = identity.username.as_deref()
        && state.store.is_managed_session(&session_id).await?
    {
        state
            .store
            .hide_shared_session(&session_id, username)
            .await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    let removed = state.store.delete_session(&session_id).await?;
    if !removed {
        return Err(ApiError::not_found("Session not found"));
    }
    super::table_ops::invalidate_analyze_cache(&state, &session_id);
    state.pools.close_pool(&session_id).await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn probe_connection(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(data): Json<ProbeRequest>,
) -> Result<Json<TestResult>, ApiError> {
    validate_probe(&data, state.config.query_max_result_rows)?;
    require_host_allowed(&state.config, &data.host)?;
    let caller = probe_caller(
        identity.username.as_deref(),
        connect.map(|Extension(connect)| connect.0),
    );
    check_probe_rate_limit(&state, &caller)?;
    let _permit = state
        .probe_slots
        .acquire()
        .await
        .map_err(|_| ApiError::service_unavailable("Probe capacity is unavailable"))?;
    Ok(Json(
        run_probe(
            &state,
            &data.host,
            data.port as u16,
            &data.username,
            &data.password,
            data.ssl_enabled,
        )
        .await,
    ))
}

pub async fn test_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(session_id): Path<String>,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Result<Json<TestResult>, ApiError> {
    let session = state
        .store
        .get_session(&session_id, identity.username.as_deref())
        .await?
        .ok_or_else(|| ApiError::not_found("Session not found"))?;
    require_host_allowed(&state.config, &session.host)?;
    let password = state
        .store
        .get_session_password(&session_id)
        .await?
        .unwrap_or_default();
    let caller = probe_caller(
        identity.username.as_deref(),
        connect.map(|Extension(connect)| connect.0),
    );
    check_probe_rate_limit(&state, &caller)?;
    let _permit = state
        .probe_slots
        .acquire()
        .await
        .map_err(|_| ApiError::service_unavailable("Probe capacity is unavailable"))?;
    let mut result = run_probe(
        &state,
        &session.host,
        session.port,
        &session.username,
        &password,
        session.ssl_enabled,
    )
    .await;
    if !result.databases.is_empty() {
        result.databases = filter_databases(&session, result.databases);
    }
    Ok(Json(result))
}

async fn run_probe(
    state: &AppState,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    ssl: bool,
) -> TestResult {
    let started = Instant::now();
    let detailed = state.config.allowed_db_hosts.is_empty() && !state.ldap_enabled();
    let connect = tokio::time::timeout(Duration::from_secs(5), async {
        let mut conn = Conn::new(probe_opts(host, port, username, password, ssl)).await?;
        let latency = (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        let version: Option<String> = conn.query_first("SELECT VERSION()").await?;
        let databases: Vec<String> = conn.query("SHOW DATABASES").await?;
        let _ = conn.disconnect().await;
        Ok::<_, MyError>((version, databases, latency))
    })
    .await;
    match connect {
        Ok(Ok((version, databases, latency))) => TestResult {
            ok: true,
            server_version: version,
            latency_ms: Some(latency),
            databases: databases
                .into_iter()
                .filter(|name| {
                    !SYSTEM_DBS
                        .iter()
                        .any(|system| system.eq_ignore_ascii_case(name))
                })
                .collect(),
            error: None,
        },
        Ok(Err(error)) => TestResult {
            ok: false,
            server_version: None,
            latency_ms: Some((started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0),
            databases: Vec::new(),
            error: Some(probe_error(&error, detailed)),
        },
        Err(_) => TestResult {
            ok: false,
            server_version: None,
            latency_ms: Some((started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0),
            databases: Vec::new(),
            error: Some("Timed out while connecting.".to_string()),
        },
    }
}

fn probe_error(error: &MyError, detailed: bool) -> String {
    if detailed {
        return crate::db::exec::format_mysql_error(error);
    }
    if let MyError::Server(server) = error {
        return match server.code {
            1045 => "The server rejected these credentials.".to_string(),
            1044 => "The account is not allowed to use that database.".to_string(),
            2005 => "Host name could not be resolved.".to_string(),
            2002 | 2003 => "The server did not accept the connection.".to_string(),
            _ => "The connection could not be established.".to_string(),
        };
    }
    if let MyError::Io(IoError::Tls(_)) = error {
        return "TLS handshake failed.".to_string();
    }
    if let MyError::Io(IoError::Io(inner)) = error {
        let text = inner.to_string().to_lowercase();
        if text.contains("lookup") || text.contains("name") || text.contains("resolve") {
            return "Host name could not be resolved.".to_string();
        }
    }
    "The connection could not be established.".to_string()
}

fn probe_caller(username: Option<&str>, peer: Option<SocketAddr>) -> String {
    username.map(str::to_string).unwrap_or_else(|| {
        peer.map(|address| address.ip().to_string())
            .unwrap_or_else(|| "unknown".to_string())
    })
}

fn prune_probe_windows(windows: &mut HashMap<String, Vec<Instant>>, now: Instant) {
    if windows.len() > PROBE_WINDOW_MAX_CALLERS {
        windows.retain(|_, stamps| {
            stamps
                .last()
                .is_some_and(|last| now.duration_since(*last) < PROBE_WINDOW)
        });
    }
}

fn check_probe_rate_limit(state: &AppState, caller: &str) -> Result<(), ApiError> {
    let now = Instant::now();
    let mut windows = state.probe_windows.lock();
    let window = windows.entry(caller.to_string()).or_default();
    window.retain(|stamp| now.duration_since(*stamp) < PROBE_WINDOW);
    if window.len() >= PROBE_RATE_LIMIT {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many probe requests. Please wait before trying again.",
        ));
    }
    window.push(now);
    prune_probe_windows(&mut windows, now);
    Ok(())
}

fn validate_create(data: &SessionCreate, max_rows: u64) -> Result<(), ApiError> {
    let name_len = data.name.chars().count();
    if name_len == 0 {
        return Err(validation_issue(
            "name",
            "string_too_short",
            "String should have at least 1 character",
            serde_json::json!(data.name),
            Some(serde_json::json!({"min_length": 1})),
        ));
    }
    if name_len > 100 {
        return Err(validation_issue(
            "name",
            "string_too_long",
            "String should have at most 100 characters",
            serde_json::json!(data.name),
            Some(serde_json::json!({"max_length": 100})),
        ));
    }
    if data.username.is_empty() {
        return Err(validation_issue(
            "username",
            "string_too_short",
            "String should have at least 1 character",
            serde_json::json!(data.username),
            Some(serde_json::json!({"min_length": 1})),
        ));
    }
    if data.port < 1 {
        return Err(validation_issue(
            "port",
            "greater_than_equal",
            "Input should be greater than or equal to 1",
            serde_json::json!(data.port),
            Some(serde_json::json!({"ge": 1})),
        ));
    }
    if data.port > 65535 {
        return Err(validation_issue(
            "port",
            "less_than_equal",
            "Input should be less than or equal to 65535",
            serde_json::json!(data.port),
            Some(serde_json::json!({"le": 65535})),
        ));
    }
    if data.query_limit < 1 {
        return Err(validation_issue(
            "query_limit",
            "greater_than_equal",
            "Input should be greater than or equal to 1",
            serde_json::json!(data.query_limit),
            Some(serde_json::json!({"ge": 1})),
        ));
    }
    if data.query_limit as u64 > max_rows {
        return Err(validation_issue(
            "query_limit",
            "less_than_equal",
            &format!("Input should be less than or equal to {max_rows}"),
            serde_json::json!(data.query_limit),
            Some(serde_json::json!({"le": max_rows})),
        ));
    }
    Ok(())
}

fn validate_update(data: &SessionUpdate, max_rows: u64) -> Result<(), ApiError> {
    if let Some(name) = &data.name {
        let len = name.chars().count();
        if len == 0 {
            return Err(validation_error(
                "name",
                "String should have at least 1 character",
            ));
        }
        if len > 100 {
            return Err(validation_error(
                "name",
                "String should have at most 100 characters",
            ));
        }
    }
    if let Some(username) = &data.username
        && username.is_empty()
    {
        return Err(validation_error(
            "username",
            "String should have at least 1 character",
        ));
    }
    if let Some(port) = data.port
        && !(1..=65535).contains(&port)
    {
        return Err(validation_error(
            "port",
            "Input should be between 1 and 65535",
        ));
    }
    if let Some(limit) = data.query_limit
        && (limit < 1 || limit as u64 > max_rows)
    {
        return Err(validation_error(
            "query_limit",
            &format!("Input should be between 1 and {max_rows}"),
        ));
    }
    Ok(())
}

fn validate_probe(data: &ProbeRequest, max_rows: u64) -> Result<(), ApiError> {
    if data.username.is_empty() {
        return Err(validation_error(
            "username",
            "String should have at least 1 character",
        ));
    }
    if !(1..=65535).contains(&data.port) {
        return Err(validation_error(
            "port",
            "Input should be between 1 and 65535",
        ));
    }
    let _ = max_rows;
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn create() -> SessionCreate {
        serde_json::from_value(serde_json::json!({
            "name": "test",
            "username": "dev",
            "password": "dev"
        }))
        .expect("session create")
    }

    fn update() -> SessionUpdate {
        serde_json::from_value(serde_json::json!({})).expect("session update")
    }

    #[test]
    fn create_validation_covers_every_bound() {
        let mut data = create();
        assert!(validate_create(&data, 100).is_ok());

        data.name.clear();
        assert!(validate_create(&data, 100).is_err());
        data.name = "x".repeat(101);
        assert!(validate_create(&data, 100).is_err());
        data.name = "test".into();

        data.username.clear();
        assert!(validate_create(&data, 100).is_err());
        data.username = "dev".into();

        for port in [0, 65_536] {
            data.port = port;
            assert!(validate_create(&data, 100).is_err());
        }
        data.port = 3306;

        data.query_limit = 0;
        assert!(validate_create(&data, 100).is_err());
        data.query_limit = 101;
        assert!(validate_create(&data, 100).is_err());
        data.query_limit = 100;
        assert!(validate_create(&data, 100).is_ok());
    }

    #[test]
    fn update_validation_covers_optional_fields() {
        let mut data = update();
        assert!(validate_update(&data, 100).is_ok());

        data.name = Some(String::new());
        assert!(validate_update(&data, 100).is_err());
        data.name = Some("x".repeat(101));
        assert!(validate_update(&data, 100).is_err());
        data.name = Some("ok".into());

        data.username = Some(String::new());
        assert!(validate_update(&data, 100).is_err());
        data.username = Some("dev".into());

        for port in [0, 65_536] {
            data.port = Some(port);
            assert!(validate_update(&data, 100).is_err());
        }
        data.port = Some(3306);

        data.query_limit = Some(0);
        assert!(validate_update(&data, 100).is_err());
        data.query_limit = Some(101);
        assert!(validate_update(&data, 100).is_err());
        data.query_limit = Some(100);
        assert!(validate_update(&data, 100).is_ok());
    }

    #[test]
    fn probe_validation_covers_required_fields() {
        let mut data: ProbeRequest = serde_json::from_value(serde_json::json!({
            "username": "dev",
            "password": "dev"
        }))
        .expect("probe");
        assert!(validate_probe(&data, 100).is_ok());
        data.username.clear();
        assert!(validate_probe(&data, 100).is_err());
        data.username = "dev".into();
        data.port = 0;
        assert!(validate_probe(&data, 100).is_err());
        data.port = 65_536;
        assert!(validate_probe(&data, 100).is_err());
    }

    #[test]
    fn probe_error_shapes_detail() {
        let error = probe_error(
            &mysql_async::Error::Server(mysql_async::ServerError {
                code: 1045,
                message: "denied".into(),
                state: "28000".into(),
            }),
            true,
        );
        assert!(error.contains("1045"), "{error}");
        assert!(error.contains("denied"), "{error}");
        let error = probe_error(
            &mysql_async::Error::Server(mysql_async::ServerError {
                code: 1045,
                message: "denied".into(),
                state: "28000".into(),
            }),
            false,
        );
        assert_eq!(error, "The server rejected these credentials.");
    }

    #[test]
    fn probe_error_maps_server_and_io_codes() {
        let server = |code| {
            mysql_async::Error::Server(mysql_async::ServerError {
                code,
                message: "server".into(),
                state: "HY000".into(),
            })
        };
        assert_eq!(
            probe_error(&server(1044), false),
            "The account is not allowed to use that database."
        );
        assert_eq!(
            probe_error(&server(2005), false),
            "Host name could not be resolved."
        );
        assert_eq!(
            probe_error(&server(2002), false),
            "The server did not accept the connection."
        );
        assert_eq!(
            probe_error(&server(2003), false),
            "The server did not accept the connection."
        );
        assert_eq!(
            probe_error(&server(9999), false),
            "The connection could not be established."
        );

        let lookup = mysql_async::Error::Io(mysql_async::IoError::Io(std::io::Error::other(
            "dns lookup failed",
        )));
        assert_eq!(
            probe_error(&lookup, false),
            "Host name could not be resolved."
        );
        let name = mysql_async::Error::Io(mysql_async::IoError::Io(std::io::Error::other(
            "host name unknown",
        )));
        assert_eq!(
            probe_error(&name, false),
            "Host name could not be resolved."
        );
        let resolve = mysql_async::Error::Io(mysql_async::IoError::Io(std::io::Error::other(
            "could not resolve",
        )));
        assert_eq!(
            probe_error(&resolve, false),
            "Host name could not be resolved."
        );
        let other = mysql_async::Error::Io(mysql_async::IoError::Io(std::io::Error::other(
            "connection reset",
        )));
        assert_eq!(
            probe_error(&other, false),
            "The connection could not be established."
        );
        let tls = mysql_async::Error::Io(mysql_async::IoError::Tls(mysql_async::TlsError::Tls(
            rustls::Error::General("tls failure".into()),
        )));
        assert_eq!(probe_error(&tls, false), "TLS handshake failed.");
        let other = mysql_async::Error::Other(Box::new(std::io::Error::other("plain")));
        assert_eq!(
            probe_error(&other, false),
            "The connection could not be established."
        );
    }

    #[test]
    fn probe_caller_and_window_pruning_cover_fallbacks() {
        let address: SocketAddr = "127.0.0.1:1234".parse().expect("address");
        assert_eq!(probe_caller(Some("alice"), None), "alice");
        assert_eq!(probe_caller(None, Some(address)), "127.0.0.1");
        assert_eq!(probe_caller(None, None), "unknown");

        let now = Instant::now();
        let stale = now - PROBE_WINDOW - Duration::from_secs(1);
        let mut windows: HashMap<String, Vec<Instant>> = (0..=PROBE_WINDOW_MAX_CALLERS)
            .map(|index| (format!("caller{index}"), vec![stale]))
            .collect();
        windows.insert("fresh".into(), vec![now]);
        prune_probe_windows(&mut windows, now);
        assert_eq!(windows.len(), 1);
        assert!(windows.contains_key("fresh"));
        windows.insert("second".into(), vec![now]);
        prune_probe_windows(&mut windows, now);
        assert_eq!(windows.len(), 2);
    }
}
