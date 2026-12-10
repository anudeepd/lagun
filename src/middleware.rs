//! HTTP middleware: authentication, session ownership, audit, security headers,
//! request ids, and cross-site write rejection.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::audit::AuditRecord;
use crate::auth::Identity;
use crate::error::ApiError;
use crate::state::AppState;

pub const APP_CSP: &str = "default-src 'self'; base-uri 'self'; connect-src 'self'; font-src 'self' data:; form-action 'self'; frame-ancestors 'none'; img-src 'self' data:; object-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'";
pub const PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=()";
pub const HASHED_ASSET_CACHE: &str = "public, max-age=31536000, immutable";
pub const SHELL_CACHE: &str = "no-cache, must-revalidate";
const AUDIT_MAX_DETAILS_CHARS: usize = 16 * 1024;
const AUDIT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const AUDIT_TRUNCATED: &str = "[truncated]";

pub async fn audit_middleware(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect| connect.0.ip());
    let public_probe = matches!(
        request.uri().path(),
        "/healthz" | "/readyz" | "/favicon.svg" | "/favicon.ico" | "/THIRD_PARTY_LICENSES.txt"
    );
    let identity = if public_probe {
        Identity::local()
    } else {
        match request_identity(&state, &request, peer) {
            Ok(identity) => identity,
            Err(error) => return error.into_response(),
        }
    };
    request.extensions_mut().insert(identity.clone());

    let path = request.uri().path().to_string();
    let method = request.method().as_str().to_string();
    let target = request
        .uri()
        .path_and_query()
        .map(|value| value.to_string())
        .expect("request URI always has a path");
    let session_id = session_id_from_path(&path);

    let should_audit = identity.username.is_some()
        && path.starts_with("/api/v1/")
        && !path.starts_with("/api/v1/presence")
        && (request.method() != Method::GET || !path.starts_with("/api/v1/admin/"));

    let (request, details) = if should_audit && is_json(request.headers()) {
        capture_details(request).await
    } else {
        (request, None)
    };

    let response = if identity.username.is_none() {
        next.run(request).await
    } else if path == "/api/v1/config/export" || path == "/api/v1/config/import" {
        ApiError::forbidden("Connection config import/export is disabled in LDAP mode")
            .into_response()
    } else if let Some(session_id) = &session_id {
        match state
            .store
            .can_access_session(session_id, identity.username.as_deref().unwrap_or_default())
            .await
        {
            Ok(true) => next.run(request).await,
            Ok(false) => ApiError::not_found("Session not found").into_response(),
            Err(error) => ApiError::internal_from(&error).into_response(),
        }
    } else {
        next.run(request).await
    };

    if should_audit {
        state.audit.record(AuditRecord {
            username: identity.username.clone().unwrap_or_default(),
            method,
            path: target,
            session_id,
            details,
            status_code: response.status().as_u16() as i64,
            duration_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
        });
    }
    response
}

fn request_identity(
    state: &AppState,
    request: &Request,
    peer: Option<std::net::IpAddr>,
) -> Result<Identity, ApiError> {
    #[cfg(feature = "ldap")]
    if let Some(user) = request.extensions().get::<ldapgate::AuthUser>() {
        return Ok(Identity::from_auth_user(
            user,
            state.is_admin_user(&user.username),
        ));
    }
    #[cfg(feature = "ldap")]
    if state.ldap_auth.is_some() {
        return Err(ApiError::unauthorized("Authentication required"));
    }
    match &state.ldap {
        Some(ldap) => match peer {
            Some(peer) => ldap.authenticate(request.headers(), peer),
            None => Err(ApiError::forbidden(
                "Requests must come through the configured LDAP proxy",
            )),
        },
        None => Ok(Identity::local()),
    }
}

fn is_json(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"))
}

async fn capture_details(request: Request) -> (Request, Option<String>) {
    let too_large = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > AUDIT_MAX_BODY_BYTES);
    if too_large {
        return (request, Some(AUDIT_TRUNCATED.to_string()));
    }
    let (parts, body) = request.into_parts();
    match axum::body::to_bytes(body, AUDIT_MAX_BODY_BYTES).await {
        Ok(bytes) => {
            let details = audit_details(&bytes);
            (Request::from_parts(parts, Body::from(bytes)), details)
        }
        Err(_) => (
            Request::from_parts(parts, Body::empty()),
            Some("[unparseable request body omitted]".to_string()),
        ),
    }
}

fn audit_details(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    let parsed: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => return Some("[unparseable request body omitted]".to_string()),
    };
    let redacted = redact(parsed);
    let rendered = serde_json::to_string(&redacted).unwrap_or_default();
    Some(cap_details(rendered))
}

fn cap_details(value: String) -> String {
    if value.chars().count() <= AUDIT_MAX_DETAILS_CHARS {
        return value;
    }
    let truncated: String = value.chars().take(AUDIT_MAX_DETAILS_CHARS).collect();
    format!("{truncated}{AUDIT_TRUNCATED}")
}

fn redact(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    if is_secret_key(&key) {
                        (key, Value::String("***".to_string()))
                    } else {
                        (key, redact(value))
                    }
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(redact).collect()),
        other => other,
    }
}

fn is_secret_key(key: &str) -> bool {
    let lowered = key.to_lowercase();
    [
        "pass",
        "secret",
        "token",
        "key",
        "auth",
        "cookie",
        "credential",
    ]
    .iter()
    .any(|part| lowered.contains(part))
}

fn session_id_from_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v1/sessions/")?;
    let id = rest.split('/').next()?;
    if id.is_empty() || id == "probe" {
        return None;
    }
    Some(id.to_string())
}

pub async fn security_headers(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(APP_CSP));
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("same-origin"));
    headers
        .entry(HeaderName::from_static("x-frame-options"))
        .or_insert(HeaderValue::from_static("DENY"));
    headers
        .entry(HeaderName::from_static("permissions-policy"))
        .or_insert(HeaderValue::from_static(PERMISSIONS_POLICY));
    if path.starts_with("/assets/") {
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static(HASHED_ASSET_CACHE));
    }
    response
}

#[cfg(feature = "ldap")]
pub async fn normalize_permissions_policy(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static(PERMISSIONS_POLICY),
    );
    response
}

pub async fn request_id(request: Request, next: Next) -> Response {
    let candidate = request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 64
                && value.chars().all(|character| {
                    character.is_ascii_alphanumeric() || "._:-".contains(character)
                })
        })
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_string());
    let mut response = next.run(request).await;
    let value = crate::api::common::header_value_or(&candidate, "invalid");
    response
        .headers_mut()
        .entry("x-request-id")
        .or_insert(value);
    response
}

pub async fn cross_site(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    if matches!(
        method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) && path.starts_with("/api/")
    {
        let fetch_site = request
            .headers()
            .get("sec-fetch-site")
            .and_then(|value| value.to_str().ok());
        let origin = request
            .headers()
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok());
        let rejected = match fetch_site {
            Some("same-origin") | Some("none") => false,
            Some("same-site") => {
                origin.is_some_and(|origin| !origin_allowed(&request, origin, state.config.dev))
            }
            Some(_) => true,
            None => {
                origin.is_some_and(|origin| !origin_allowed(&request, origin, state.config.dev))
            }
        };
        if rejected {
            return ApiError::forbidden("Cross-origin request rejected").into_response();
        }
    }
    next.run(request).await
}

fn origin_allowed(request: &Request, origin: &str, dev_mode: bool) -> bool {
    let mut allowed: Vec<String> = Vec::new();
    if let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    {
        allowed.push(host.to_string());
    }
    if let Some(forwarded) = request
        .headers()
        .get("x-forwarded-host")
        .and_then(|value| value.to_str().ok())
    {
        let first = forwarded.split(',').next().unwrap_or_default();
        allowed.push(first.trim().to_string());
    }
    if dev_mode {
        allowed.push("localhost:5173".to_string());
        allowed.push("127.0.0.1:5173".to_string());
    }
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let netloc = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    allowed.iter().any(|candidate| candidate == &netloc)
}

pub fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::config::{Config, CryptoConfig, LdapConfig};
    use crate::state::AppState;
    use tower::util::ServiceExt;

    fn test_config(
        directory: &tempfile::TempDir,
        ldap_path: std::path::PathBuf,
        proxy_mode: bool,
    ) -> Arc<Config> {
        Arc::new(Config {
            db_path: directory.path().join("lagun.db"),
            sqlite_busy: std::time::Duration::from_millis(10),
            sqlite_pool_size: 1,
            audit_warning_interval: std::time::Duration::from_secs(60),
            pool_max_size: 1,
            global_connection_limit: 1,
            acquire_timeout: std::time::Duration::from_secs(1),
            pool_idle: std::time::Duration::from_secs(1),
            pool_reap_interval: std::time::Duration::from_secs(1),
            pool_close_grace: std::time::Duration::from_secs(1),
            db_healthcheck_interval: std::time::Duration::from_secs(1),
            query_max_runtime: std::time::Duration::from_secs(1),
            query_max_result_rows: 10,
            export_max_runtime: std::time::Duration::from_secs(1),
            export_max_concurrency: 1,
            export_queue_timeout: std::time::Duration::from_secs(1),
            bulk_max_statements: 1,
            bulk_max_body_bytes: 1024,
            bulk_max_statement_bytes: 1024,
            bulk_lock_wait_timeout: 1,
            bulk_max_runtime: std::time::Duration::from_secs(1),
            import_max_file_bytes: 1024,
            import_max_runtime: std::time::Duration::from_secs(1),
            import_max_batch_bytes: 1024,
            import_max_statement_bytes: 1024,
            allowed_db_hosts: Vec::new(),
            ldap: Some(LdapConfig {
                proxy_mode,
                config_path: ldap_path,
                trusted_proxies: vec!["127.0.0.0/8".parse().unwrap()],
                user_header: "x-forwarded-user".into(),
                admin_users: Vec::new(),
                connections_config: None,
            }),
            log_file: None,
            dev: false,
            static_dir: None,
            crypto: CryptoConfig {
                keyring_service: "unused".into(),
                keyring_account: "unused".into(),
                fallback_key_path: directory.path().join("master.key"),
                disable_keyring: true,
            },
        })
    }

    #[test]
    fn audit_details_covers_empty_invalid_and_redaction() {
        assert!(audit_details(b"").is_none());
        assert_eq!(
            audit_details(b"not json").as_deref(),
            Some("[unparseable request body omitted]")
        );
        let redacted =
            audit_details(br#"{"password":"x","nested":{"token":"y"},"ok":1}"#).expect("details");
        assert!(redacted.contains("\"password\":\"***\""), "{redacted}");
        assert!(redacted.contains("\"token\":\"***\""), "{redacted}");
        assert!(redacted.contains("\"ok\":1"), "{redacted}");
        assert_eq!(
            redact(serde_json::json!([1, "x"])),
            serde_json::json!([1, "x"])
        );
    }

    #[test]
    fn cap_details_truncates_at_the_limit() {
        assert_eq!(cap_details("short".into()), "short");
        let long = "x".repeat(AUDIT_MAX_DETAILS_CHARS + 10);
        let capped = cap_details(long);
        assert!(capped.ends_with(AUDIT_TRUNCATED));
        assert_eq!(
            capped.chars().count(),
            AUDIT_MAX_DETAILS_CHARS + AUDIT_TRUNCATED.chars().count()
        );
    }

    #[test]
    fn secret_keys_and_session_paths_cover_names() {
        for key in [
            "password",
            "SECRET",
            "csrf_token",
            "api-key",
            "authorization",
            "cookies",
            "credentials",
        ] {
            assert!(is_secret_key(key), "{key}");
        }
        assert!(!is_secret_key("username"));
        assert_eq!(
            session_id_from_path("/api/v1/sessions/abc/query").as_deref(),
            Some("abc")
        );
        assert_eq!(session_id_from_path("/api/v1/sessions/probe"), None);
        assert_eq!(session_id_from_path("/api/v1/sessions/"), None);
        assert_eq!(session_id_from_path("/healthz"), None);
    }

    #[test]
    fn origin_allowed_checks_host_and_forwarded_host() {
        let request = Request::builder()
            .header(header::HOST, "example.test")
            .header("x-forwarded-host", "proxy.test, other")
            .body(Body::empty())
            .expect("request");
        assert!(origin_allowed(&request, "http://example.test", false));
        assert!(origin_allowed(&request, "https://example.test:443", false));
        assert!(origin_allowed(&request, "http://proxy.test:80", false));
        assert!(!origin_allowed(&request, "http://other.test", false));
        assert!(origin_allowed(&request, "http://localhost:5173", true));
        assert!(!origin_allowed(&request, "not a url", false));
        assert!(!origin_allowed(&request, "mailto:user@example.test", false));

        let bare = Request::builder().body(Body::empty()).expect("bare");
        assert!(!origin_allowed(&bare, "http://example.test", false));
    }

    #[test]
    fn is_json_and_rounding_cover_headers() {
        let mut headers = axum::http::HeaderMap::new();
        assert!(!is_json(&headers));
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        assert!(is_json(&headers));
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        assert!(!is_json(&headers));
        assert_eq!(round2(1.234), 1.23);
        assert_eq!(round2(-1.235), -1.24);
    }

    #[tokio::test]
    async fn ldap_middleware_requires_connect_info_and_session_access() {
        use axum::extract::ConnectInfo;
        use axum::routing::get;

        let directory = tempfile::tempdir().unwrap();
        let ldap_path = directory.path().join("ldapgate.yaml");
        std::fs::write(&ldap_path, "ldap:\n  allowed_users:\n    - alice\n").unwrap();
        let config = test_config(&directory, ldap_path, true);
        let state = AppState::new(config).await.unwrap();
        let router = axum::Router::new()
            .route("/", get(|| async { "ok" }))
            .route("/api/v1/sessions/{id}", get(|| async { "session" }))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                audit_middleware,
            ));

        // Without peer connection info the LDAP middleware fails closed.
        let response = router
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);

        let mut request = Request::builder()
            .uri("/")
            .header("x-forwarded-user", "alice")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let mut request = Request::builder()
            .uri("/api/v1/config/export")
            .method(Method::POST)
            .header("x-forwarded-user", "alice")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);

        let mut request = Request::builder()
            .uri("/api/v1/sessions/missing")
            .header("x-forwarded-user", "alice")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);

        // Flush audit events before closing the store to prove rejected calls were recorded.
        state.audit.shutdown().await;
        let audit_rows = state
            .store
            .list_audit(Some("alice"), None, 10, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(audit_rows.len(), 2);
        assert_eq!(audit_rows[0].status_code, 404);
        assert_eq!(audit_rows[1].status_code, 403);

        // A store failure while checking session ownership becomes a 500.
        state.store.close().await;
        let mut request = Request::builder()
            .uri("/api/v1/sessions/abc")
            .header("x-forwarded-user", "alice")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        state.restore_ldap_user("alice");
        state.shutdown().await;
    }

    #[cfg(feature = "ldap")]
    #[tokio::test]
    async fn embedded_auth_rejects_unauthenticated_requests() {
        let directory = tempfile::tempdir().unwrap();
        let ldap_path = directory.path().join("ldapgate.yaml");
        std::fs::write(&ldap_path, include_str!("../tests/fixtures/ldap.yaml")).unwrap();
        let state = AppState::new(test_config(&directory, ldap_path, false))
            .await
            .unwrap();
        let request = Request::builder().body(Body::empty()).unwrap();
        let error = request_identity(&state, &request, None).unwrap_err();
        assert_eq!(error.status, axum::http::StatusCode::UNAUTHORIZED);
        state.restore_ldap_user("alice");
        state.shutdown().await;
    }

    #[cfg(feature = "ldap")]
    #[tokio::test]
    async fn ldap_router_preserves_app_csp_and_branded_login() {
        use base64::Engine as _;

        let directory = tempfile::tempdir().unwrap();
        let ldap_path = directory.path().join("ldapgate.yaml");
        let yaml = format!(
            "{}  app_name: Internal Apps\n",
            include_str!("../tests/fixtures/ldap.yaml")
        );
        std::fs::write(&ldap_path, &yaml).unwrap();
        let mut state = AppState::new(test_config(&directory, ldap_path, true))
            .await
            .unwrap();
        let gate = ldapgate::Config::from_yaml(&yaml).unwrap();
        let dir = Arc::new(ldapgate::StaticDirectory::new().with_user("alice", "secret"));
        let auth = crate::ldap_gate::build_auth_with(gate, dir).unwrap();
        Arc::get_mut(&mut state).unwrap().ldap_auth = Some(auth);

        let router = crate::api::router(state.clone());

        let login = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_auth/login")
                    .header(header::ACCEPT, "text/html")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), axum::http::StatusCode::OK);
        assert!(login.headers().get("x-request-id").is_some());
        assert_eq!(
            login
                .headers()
                .get("permissions-policy")
                .unwrap()
                .to_str()
                .unwrap(),
            PERMISSIONS_POLICY
        );
        let login_csp = login
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(login_csp.contains("'nonce-"), "{login_csp}");
        let login_body = axum::body::to_bytes(login.into_body(), usize::MAX)
            .await
            .unwrap();
        let login_html = String::from_utf8_lossy(&login_body);
        assert!(login_html.contains("<title>Sign in — Lagun</title>"));
        assert!(login_html.contains("<h1 class=\"logo-text\">Lagun</h1>"));
        assert!(!login_html.contains("Internal Apps"));

        let credentials = base64::engine::general_purpose::STANDARD.encode("alice:secret");
        let shell = router
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::AUTHORIZATION, format!("Basic {credentials}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(shell.status(), axum::http::StatusCode::OK);
        assert!(shell.headers().get("x-request-id").is_some());
        assert_eq!(
            shell
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap(),
            APP_CSP
        );
        assert_eq!(
            shell
                .headers()
                .get(header::REFERRER_POLICY)
                .unwrap()
                .to_str()
                .unwrap(),
            "same-origin"
        );
        assert_eq!(
            shell
                .headers()
                .get("permissions-policy")
                .unwrap()
                .to_str()
                .unwrap(),
            PERMISSIONS_POLICY
        );
        state.shutdown().await;
    }

    #[tokio::test]
    async fn capture_details_handles_bodies_and_limits() {
        let request = Request::builder()
            .method(Method::POST)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"password":"secret","ok":1}"#))
            .unwrap();
        let (request, details) = capture_details(request).await;
        assert!(details.unwrap().contains("\"password\":\"***\""));
        let body = axum::body::to_bytes(request.into_body(), 1024)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("secret"));

        let request = Request::builder()
            .method(Method::POST)
            .body(Body::from("not json"))
            .unwrap();
        let (_, details) = capture_details(request).await;
        assert_eq!(
            details.as_deref(),
            Some("[unparseable request body omitted]")
        );

        let request = Request::builder()
            .method(Method::POST)
            .body(Body::empty())
            .unwrap();
        let (_, details) = capture_details(request).await;
        assert!(details.is_none());

        // A declared oversized body is not read at all.
        let request = Request::builder()
            .method(Method::POST)
            .header(
                header::CONTENT_LENGTH,
                (AUDIT_MAX_BODY_BYTES + 1).to_string(),
            )
            .body(Body::from("body"))
            .unwrap();
        let (request, details) = capture_details(request).await;
        assert_eq!(details.as_deref(), Some(AUDIT_TRUNCATED));
        assert_eq!(
            axum::body::to_bytes(request.into_body(), 1024)
                .await
                .unwrap()
                .len(),
            4
        );

        // An unparseable content-length is ignored; an actually oversized body
        // fails the read and is replaced with an empty body.
        let request = Request::builder()
            .method(Method::POST)
            .header(header::CONTENT_LENGTH, "not-a-number")
            .body(Body::from(vec![b'x'; AUDIT_MAX_BODY_BYTES + 1]))
            .unwrap();
        let (request, details) = capture_details(request).await;
        assert_eq!(
            details.as_deref(),
            Some("[unparseable request body omitted]")
        );
        assert!(
            axum::body::to_bytes(request.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn security_headers_fill_missing_and_keep_existing_values() {
        let router = axum::Router::new()
            .route("/assets/app.js", axum::routing::get(|| async { "asset" }))
            .route(
                "/api/v1/custom",
                axum::routing::get(|| async {
                    (
                        [(header::CONTENT_SECURITY_POLICY, "custom-policy")],
                        "custom",
                    )
                }),
            )
            .layer(axum::middleware::from_fn(security_headers));

        let response = router
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap(),
            APP_CSP
        );
        assert_eq!(
            response
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .unwrap(),
            "nosniff"
        );
        assert_eq!(
            response.headers().get(header::REFERRER_POLICY).unwrap(),
            "same-origin"
        );
        assert_eq!(response.headers().get("x-frame-options").unwrap(), "DENY");
        assert_eq!(
            response.headers().get("permissions-policy").unwrap(),
            PERMISSIONS_POLICY
        );
        assert!(response.headers().get(header::CACHE_CONTROL).is_none());

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/app.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            HASHED_ASSET_CACHE
        );

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/custom")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap(),
            "custom-policy"
        );
    }

    #[tokio::test]
    async fn request_ids_are_validated_or_generated() {
        let router = axum::Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(request_id));

        for (candidate, expected) in [
            (
                Some("abc-123._:XYZ".to_string()),
                Some("abc-123._:XYZ".to_string()),
            ),
            (None, None),
            (Some(String::new()), None),
            (Some("bad id".to_string()), None),
            (Some("x".repeat(65)), None),
        ] {
            let mut request = Request::builder().uri("/");
            if let Some(candidate) = candidate {
                request = request.header("x-request-id", candidate);
            }
            let response = router
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let actual = response
                .headers()
                .get("x-request-id")
                .map(|value| value.to_str().unwrap().to_string());
            match expected {
                Some(expected) => assert_eq!(actual.as_deref(), Some(expected.as_str())),
                None => {
                    let generated = actual.expect("generated request id");
                    assert_eq!(generated.len(), 12);
                    assert!(generated.chars().all(|c| c.is_ascii_hexdigit()));
                }
            }
        }
    }

    #[tokio::test]
    async fn cross_site_rejects_writes_from_foreign_origins() {
        let directory = tempfile::tempdir().unwrap();
        let ldap_path = directory.path().join("ldapgate.yaml");
        std::fs::write(&ldap_path, "ldap:\n  allowed_users:\n    - alice\n").unwrap();
        let state = AppState::new(test_config(&directory, ldap_path, true))
            .await
            .unwrap();
        let router = axum::Router::new()
            .route(
                "/api/v1/thing",
                axum::routing::post(|| async { "posted" }).get(|| async { "read" }),
            )
            .route(
                "/healthz",
                axum::routing::get(|| async { "ok" }).post(|| async { "ok" }),
            )
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                cross_site,
            ));

        let request = |method: Method, path: &str, headers: Vec<(&str, &str)>| {
            let mut builder = Request::builder().method(method).uri(path);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            builder.body(Body::empty()).unwrap()
        };

        let cases: Vec<(Request, u16)> = vec![
            (
                request(
                    Method::POST,
                    "/api/v1/thing",
                    vec![("sec-fetch-site", "same-origin")],
                ),
                200,
            ),
            (
                request(
                    Method::POST,
                    "/api/v1/thing",
                    vec![("sec-fetch-site", "none")],
                ),
                200,
            ),
            (
                request(
                    Method::POST,
                    "/api/v1/thing",
                    vec![
                        ("sec-fetch-site", "same-site"),
                        (header::ORIGIN.as_str(), "http://example.test"),
                        (header::HOST.as_str(), "example.test"),
                    ],
                ),
                200,
            ),
            (
                request(
                    Method::POST,
                    "/api/v1/thing",
                    vec![("sec-fetch-site", "same-site")],
                ),
                200,
            ),
            (
                request(
                    Method::POST,
                    "/api/v1/thing",
                    vec![
                        ("sec-fetch-site", "same-site"),
                        (header::ORIGIN.as_str(), "http://evil.test"),
                    ],
                ),
                403,
            ),
            (
                request(
                    Method::POST,
                    "/api/v1/thing",
                    vec![("sec-fetch-site", "cross-site")],
                ),
                403,
            ),
            (
                request(
                    Method::POST,
                    "/api/v1/thing",
                    vec![(header::ORIGIN.as_str(), "http://evil.test")],
                ),
                403,
            ),
            (request(Method::POST, "/api/v1/thing", vec![]), 200),
            (
                request(
                    Method::GET,
                    "/api/v1/thing",
                    vec![("sec-fetch-site", "cross-site")],
                ),
                200,
            ),
            (
                request(
                    Method::POST,
                    "/healthz",
                    vec![("sec-fetch-site", "cross-site")],
                ),
                200,
            ),
        ];
        for (request, status) in cases {
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status().as_u16(), status);
        }
        state.shutdown().await;
    }
}
