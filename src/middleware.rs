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
        match &state.ldap {
            Some(ldap) => match peer {
                Some(peer) => match ldap.authenticate(request.headers(), peer) {
                    Ok(identity) => identity,
                    Err(error) => return error.into_response(),
                },
                None => {
                    return ApiError::forbidden(
                        "Requests must come through the configured LDAP proxy",
                    )
                    .into_response();
                }
            },
            None => Identity::local(),
        }
    };
    request.extensions_mut().insert(identity.clone());

    let path = request.uri().path().to_string();
    let method = request.method().as_str().to_string();
    let target = request
        .uri()
        .path_and_query()
        .map(|value| value.to_string())
        .unwrap_or_else(|| path.clone());
    let session_id = session_id_from_path(&path);

    if identity.username.is_some() {
        if path == "/api/v1/config/export" || path == "/api/v1/config/import" {
            return ApiError::forbidden("Connection config import/export is disabled in LDAP mode")
                .into_response();
        }
        if let Some(session_id) = &session_id {
            match state
                .store
                .can_access_session(session_id, identity.username.as_deref().unwrap_or_default())
                .await
            {
                Ok(true) => {}
                Ok(false) => return ApiError::not_found("Session not found").into_response(),
                Err(error) => return ApiError::internal_from(&error).into_response(),
            }
        }
    }

    let should_audit = identity.username.is_some()
        && path.starts_with("/api/v1/")
        && !path.starts_with("/api/v1/presence")
        && (request.method() != Method::GET || !path.starts_with("/api/v1/admin/"));

    let (request, details) = if should_audit && is_json(request.headers()) {
        capture_details(request).await
    } else {
        (request, None)
    };

    let response = next.run(request).await;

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
    if path.starts_with("/assets/") {
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static(HASHED_ASSET_CACHE));
    }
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
    if let Ok(value) = HeaderValue::from_str(&candidate) {
        response
            .headers_mut()
            .entry("x-request-id")
            .or_insert(value);
    }
    response
}

pub async fn cross_site(request: Request, next: Next) -> Response {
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
            Some("same-site") => origin.is_some_and(|origin| !origin_allowed(&request, origin)),
            Some(_) => true,
            None => origin.is_some_and(|origin| !origin_allowed(&request, origin)),
        };
        if rejected {
            return ApiError::forbidden("Cross-origin request rejected").into_response();
        }
    }
    next.run(request).await
}

fn origin_allowed(request: &Request, origin: &str) -> bool {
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
        && let Some(first) = forwarded.split(',').next()
    {
        allowed.push(first.trim().to_string());
    }
    if std::env::var_os("LAGUN_DEV").is_some() {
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
mod tests {
    use super::*;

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
        assert!(origin_allowed(&request, "http://example.test"));
        assert!(origin_allowed(&request, "https://example.test:443"));
        assert!(origin_allowed(&request, "http://proxy.test:80"));
        assert!(!origin_allowed(&request, "http://other.test"));
        assert!(!origin_allowed(&request, "not a url"));
        assert!(!origin_allowed(&request, "mailto:user@example.test"));

        let bare = Request::builder().body(Body::empty()).expect("bare");
        assert!(!origin_allowed(&bare, "http://example.test"));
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
}
