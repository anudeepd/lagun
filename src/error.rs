//! HTTP and startup errors.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(String);

impl ConfigError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Response body detail. FastAPI writes a string for `HTTPException` and an
/// array of issues for request-model validation failures; both exist here.
#[derive(Debug, Clone)]
pub enum Detail {
    Text(String),
    Json(Value),
}

impl From<String> for Detail {
    fn from(value: String) -> Self {
        Detail::Text(value)
    }
}

impl From<&str> for Detail {
    fn from(value: &str) -> Self {
        Detail::Text(value.to_string())
    }
}

impl Detail {
    fn into_value(self) -> Value {
        match self {
            Detail::Text(text) => Value::String(text),
            Detail::Json(value) => value,
        }
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub detail: Detail,
    pub headers: Vec<(header::HeaderName, HeaderValue)>,
}

impl ApiError {
    pub fn new(status: StatusCode, detail: impl Into<Detail>) -> Self {
        Self {
            status,
            detail: detail.into(),
            headers: Vec::new(),
        }
    }

    pub fn bad_request(detail: impl Into<Detail>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, detail)
    }

    pub fn unauthorized(detail: impl Into<Detail>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, detail)
    }

    pub fn forbidden(detail: impl Into<Detail>) -> Self {
        Self::new(StatusCode::FORBIDDEN, detail)
    }

    pub fn not_found(detail: impl Into<Detail>) -> Self {
        Self::new(StatusCode::NOT_FOUND, detail)
    }

    pub fn conflict(detail: impl Into<Detail>) -> Self {
        Self::new(StatusCode::CONFLICT, detail)
    }

    pub fn unprocessable(detail: impl Into<Detail>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, detail)
    }

    pub fn too_large(detail: impl Into<Detail>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, detail)
    }

    pub fn internal(detail: impl Into<Detail>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, detail)
    }

    pub fn bad_gateway(detail: impl Into<Detail>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, detail)
    }

    pub fn service_unavailable(detail: impl Into<Detail>) -> Self {
        let mut error = Self::new(StatusCode::SERVICE_UNAVAILABLE, detail);
        error
            .headers
            .push((header::RETRY_AFTER, HeaderValue::from_static("1")));
        error
    }

    pub fn with_header(mut self, name: header::HeaderName, value: HeaderValue) -> Self {
        self.headers.push((name, value));
        self
    }

    pub fn internal_from(error: &dyn std::error::Error) -> Self {
        tracing::error!(error = %error, "request failed");
        Self::internal("Internal Server Error")
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Detail::Text(text) => formatter.write_str(text),
            Detail::Json(value) => write!(formatter, "{value}"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            Json(json!({ "detail": self.detail.into_value() })),
        )
            .into_response();
        for (name, value) in self.headers {
            response.headers_mut().insert(name, value);
        }
        response
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        ApiError::internal_from(&error)
    }
}

impl From<crate::store::StoreError> for ApiError {
    fn from(error: crate::store::StoreError) -> Self {
        match error {
            crate::store::StoreError::Sqlx(error) => ApiError::internal_from(&error),
            crate::store::StoreError::Crypto(crate::crypto::CryptoError::Decrypt) => {
                ApiError::internal(CREDENTIAL_DECRYPT_MESSAGE)
            }
            crate::store::StoreError::Crypto(error) => ApiError::internal(error.to_string()),
            crate::store::StoreError::BadCursor => {
                ApiError::bad_request("invalid connection cursor")
            }
            crate::store::StoreError::Other(message) => ApiError::internal(message),
        }
    }
}

impl From<mysql_async::Error> for ApiError {
    fn from(error: mysql_async::Error) -> Self {
        ApiError::internal_from(&error)
    }
}

/// Failure to open a saved connection, surfaced as 502 with the same wording as
/// the Python server so operators' runbooks keep working.
#[derive(Debug, Clone)]
pub struct DatabaseConnectionError {
    pub session_name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub cause: String,
}

impl std::fmt::Display for DatabaseConnectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Could not connect to {}:{} as {} for '{}': {}",
            self.host, self.port, self.username, self.session_name, self.cause
        )
    }
}

impl std::error::Error for DatabaseConnectionError {}

impl From<DatabaseConnectionError> for ApiError {
    fn from(error: DatabaseConnectionError) -> Self {
        ApiError::bad_gateway(error.to_string())
    }
}

pub const CAPACITY_MESSAGE: &str = "Database is busy. Try again after active queries finish.";

#[derive(Debug, Clone)]
pub struct DatabaseCapacityError;

impl std::fmt::Display for DatabaseCapacityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(CAPACITY_MESSAGE)
    }
}

impl std::error::Error for DatabaseCapacityError {}

impl From<DatabaseCapacityError> for ApiError {
    fn from(_: DatabaseCapacityError) -> Self {
        ApiError::service_unavailable(CAPACITY_MESSAGE)
    }
}

#[derive(Debug, Clone)]
pub struct CredentialDecryptError;

pub const CREDENTIAL_DECRYPT_MESSAGE: &str = "Stored credentials cannot be decrypted — the master key changed since they were saved. Re-enter the password for this connection.";

impl std::fmt::Display for CredentialDecryptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(CREDENTIAL_DECRYPT_MESSAGE)
    }
}

impl std::error::Error for CredentialDecryptError {}

impl From<CredentialDecryptError> for ApiError {
    fn from(_: CredentialDecryptError) -> Self {
        ApiError::internal(CREDENTIAL_DECRYPT_MESSAGE)
    }
}

#[derive(Debug, Clone)]
pub struct HostNotAllowedError;

pub const HOST_NOT_ALLOWED_MESSAGE: &str =
    "Connections to this host are not allowed by this server's configuration.";

impl std::fmt::Display for HostNotAllowedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(HOST_NOT_ALLOWED_MESSAGE)
    }
}

impl std::error::Error for HostNotAllowedError {}

impl From<HostNotAllowedError> for ApiError {
    fn from(_: HostNotAllowedError) -> Self {
        ApiError::forbidden(HOST_NOT_ALLOWED_MESSAGE)
    }
}
