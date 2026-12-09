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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn api_errors_render_status_detail_and_headers() {
        let cases = [
            (ApiError::bad_request("bad"), StatusCode::BAD_REQUEST),
            (ApiError::unauthorized("no"), StatusCode::UNAUTHORIZED),
            (ApiError::forbidden("stop"), StatusCode::FORBIDDEN),
            (ApiError::not_found("gone"), StatusCode::NOT_FOUND),
            (ApiError::conflict("clash"), StatusCode::CONFLICT),
            (
                ApiError::unprocessable("invalid"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (ApiError::too_large("big"), StatusCode::PAYLOAD_TOO_LARGE),
            (
                ApiError::internal("oops"),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (ApiError::bad_gateway("upstream"), StatusCode::BAD_GATEWAY),
            (
                ApiError::service_unavailable("busy"),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ];
        for (error, status) in cases {
            assert_eq!(error.status, status);
            let response = error.into_response();
            assert_eq!(response.status(), status);
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert!(body["detail"].is_string());
        }

        let error = ApiError::unprocessable(Detail::Json(json!([{"field": "x"}])));
        assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error.detail.into_value(), json!([{"field": "x"}]));

        let error = ApiError::new(StatusCode::IM_A_TEAPOT, String::from("tea"));
        assert_eq!(error.to_string(), "tea");
        let error = ApiError::new(StatusCode::IM_A_TEAPOT, "tea");
        assert_eq!(error.to_string(), "tea");
        let error = ApiError::new(StatusCode::IM_A_TEAPOT, Detail::Json(json!({"a": 1})));
        assert_eq!(error.to_string(), "{\"a\":1}");

        let error = ApiError::service_unavailable("busy");
        assert_eq!(
            error.headers[0].0,
            header::RETRY_AFTER,
            "retry-after present"
        );
        let error = ApiError::internal("x")
            .with_header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        let response = error.into_response();
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );

        let internal = ApiError::internal_from(&std::io::Error::other("boom"));
        assert_eq!(internal.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(internal.to_string(), "Internal Server Error");
    }

    #[tokio::test]
    async fn store_and_database_errors_map_to_expected_responses() {
        let sqlx: ApiError = sqlx::Error::RowNotFound.into();
        assert_eq!(sqlx.status, StatusCode::INTERNAL_SERVER_ERROR);

        let store_sqlx: ApiError = crate::store::StoreError::Sqlx(sqlx::Error::RowNotFound).into();
        assert_eq!(store_sqlx.status, StatusCode::INTERNAL_SERVER_ERROR);

        let decrypt: ApiError =
            crate::store::StoreError::Crypto(crate::crypto::CryptoError::Decrypt).into();
        assert_eq!(decrypt.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(decrypt.to_string(), CREDENTIAL_DECRYPT_MESSAGE);

        let crypto: ApiError =
            crate::store::StoreError::Crypto(crate::crypto::CryptoError::Unavailable("key".into()))
                .into();
        assert_eq!(crypto.status, StatusCode::INTERNAL_SERVER_ERROR);
        let cursor: ApiError = crate::store::StoreError::BadCursor.into();
        assert_eq!(cursor.status, StatusCode::BAD_REQUEST);
        assert_eq!(cursor.to_string(), "invalid connection cursor");
        let other: ApiError = crate::store::StoreError::Other("other".into()).into();
        assert_eq!(other.to_string(), "other");

        let mysql: ApiError =
            mysql_async::Error::Other(Box::new(std::io::Error::other("mysql"))).into();
        assert_eq!(mysql.status, StatusCode::INTERNAL_SERVER_ERROR);

        let connection = DatabaseConnectionError {
            session_name: "session".into(),
            host: "127.0.0.1".into(),
            port: 3306,
            username: "user".into(),
            cause: "refused".into(),
        };
        assert_eq!(
            connection.to_string(),
            "Could not connect to 127.0.0.1:3306 as user for 'session': refused"
        );
        let api: ApiError = connection.into();
        assert_eq!(api.status, StatusCode::BAD_GATEWAY);

        assert_eq!(ConfigError::new("bad config").to_string(), "bad config");
        assert_eq!(DatabaseCapacityError.to_string(), CAPACITY_MESSAGE);
        assert_eq!(
            CredentialDecryptError.to_string(),
            CREDENTIAL_DECRYPT_MESSAGE
        );
        assert_eq!(HostNotAllowedError.to_string(), HOST_NOT_ALLOWED_MESSAGE);
        let capacity: ApiError = DatabaseCapacityError.into();
        assert_eq!(capacity.status, StatusCode::SERVICE_UNAVAILABLE);
        let credential: ApiError = CredentialDecryptError.into();
        assert_eq!(credential.status, StatusCode::INTERNAL_SERVER_ERROR);
        let host: ApiError = HostNotAllowedError.into();
        assert_eq!(host.status, StatusCode::FORBIDDEN);
    }
}
