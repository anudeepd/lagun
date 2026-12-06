//! Server configuration, backup export, and backup import.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Extension, Multipart, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use chrono::{SecondsFormat, Utc};
use rand::RngCore;
use serde_json::Value;

use crate::auth::Identity;
use crate::crypto::{KDF_ITERATIONS, KDF_NAME, encode_salt, fernet_from_passphrase};
use crate::error::ApiError;
use crate::models::{
    ConfigImportResult, ExportRequest, ExportedSession, ServerConfig, SessionCreate, SessionExport,
};
use crate::state::AppState;

const EXPORT_VERSION: i64 = 1;
const CONFIG_IMPORT_MAX_BYTES: usize = 5 * 1024 * 1024;

pub async fn server_config(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
) -> Json<ServerConfig> {
    let ldap_enabled = state.ldap_enabled();
    let idle = if ldap_enabled {
        state
            .ldap
            .as_ref()
            .map(|ldap| ldap.idle_timeout)
            .unwrap_or(0)
    } else {
        0
    };
    Json(ServerConfig {
        ldap_enabled,
        ldap_idle_timeout: idle,
        is_admin: ldap_enabled && identity.admin,
        query_max_result_rows: state.config.query_max_result_rows,
    })
}

pub async fn export_config(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ExportRequest>,
) -> Result<Response, ApiError> {
    if request.passphrase.is_empty() {
        return Err(ApiError::bad_request(
            "A passphrase is required to protect the exported passwords",
        ));
    }
    let raw = state.store.list_sessions_raw().await?;
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let passphrase = request.passphrase.clone();
    let fernet = tokio::task::spawn_blocking(move || fernet_from_passphrase(&passphrase, &salt))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let mut sessions = Vec::with_capacity(raw.len());
    for session in raw {
        let plaintext = state
            .crypto
            .decrypt_password(&session.password_enc)
            .await
            .map_err(|error| ApiError::from(crate::store::StoreError::Crypto(error)))?;
        let encrypted = fernet.encrypt(plaintext.as_bytes());
        sessions.push(ExportedSession {
            source_id: session.id,
            name: session.name,
            host: session.host,
            port: session.port,
            username: session.username,
            password_enc: encrypted,
            default_db: session.default_db,
            query_limit: session.query_limit,
            ssl_enabled: session.ssl_enabled,
            selected_databases: session.selected_databases,
        });
    }
    let export = SessionExport {
        version: EXPORT_VERSION,
        exported_at: Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
        kdf: KDF_NAME.to_string(),
        kdf_salt: encode_salt(&salt),
        kdf_iterations: KDF_ITERATIONS,
        sessions,
    };
    let body = serde_json::to_vec_pretty(&export)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let timestamp = Utc::now().format("%Y%m%d_%H%M%S");
    let filename = format!("lagun_sessions_{timestamp}.json");
    let mut response = Body::from(body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

pub async fn import_config(
    State(state): State<Arc<AppState>>,
    mut multipart: Multipart,
) -> Result<Json<ConfigImportResult>, ApiError> {
    let mut passphrase: Option<String> = None;
    let mut file_bytes: Option<Vec<u8>> = None;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|error| ApiError::bad_request(error.to_string()))?
    {
        match field.name() {
            Some("passphrase") => {
                passphrase = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| ApiError::bad_request(error.to_string()))?,
                );
            }
            Some("file") => {
                let mut bytes = Vec::new();
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|error| ApiError::bad_request(error.to_string()))?
                {
                    bytes.extend_from_slice(&chunk);
                    if bytes.len() > CONFIG_IMPORT_MAX_BYTES {
                        return Err(ApiError::too_large("File too large (max 5 MB)"));
                    }
                }
                file_bytes = Some(bytes);
            }
            _ => {}
        }
    }
    let Some(passphrase) = passphrase else {
        return Err(crate::api::validation_error("passphrase", "Field required"));
    };
    if passphrase.is_empty() {
        return Err(ApiError::bad_request(
            "A passphrase is required to decrypt the imported passwords",
        ));
    }
    let Some(file_bytes) = file_bytes else {
        return Err(crate::api::validation_error("file", "Field required"));
    };
    if file_bytes.len() > CONFIG_IMPORT_MAX_BYTES {
        return Err(ApiError::too_large("File too large (max 5 MB)"));
    }
    let text = String::from_utf8(file_bytes)
        .map_err(|error| ApiError::bad_request(format!("Invalid JSON: {error}")))?;
    let payload: Value = serde_json::from_str(&text)
        .map_err(|error| ApiError::bad_request(format!("Invalid JSON: {error}")))?;
    let Some(object) = payload.as_object() else {
        return Err(ApiError::bad_request(
            "Invalid export: root value must be an object",
        ));
    };
    if object.get("version").and_then(Value::as_i64) != Some(EXPORT_VERSION) {
        return Err(ApiError::bad_request(format!(
            "Unsupported export version: {}",
            object
                .get("version")
                .map(|value| value.to_string())
                .unwrap_or_else(|| "null".to_string())
        )));
    }
    if object.get("kdf").and_then(Value::as_str) != Some(KDF_NAME) {
        return Err(ApiError::bad_request("Unsupported password key derivation"));
    }
    if object.get("kdf_iterations").and_then(Value::as_u64) != Some(KDF_ITERATIONS as u64) {
        return Err(ApiError::bad_request(
            "Unsupported password key derivation parameters",
        ));
    }
    let salt_text = object
        .get("kdf_salt")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("Malformed kdf_salt: missing field"))?;
    let salt = crate::crypto::decode_salt(salt_text)
        .map_err(|_| ApiError::bad_request("Malformed kdf_salt: invalid base64".to_string()))?;
    if salt.len() != 16 {
        return Err(ApiError::bad_request(
            "Malformed kdf_salt: expected 16 bytes",
        ));
    }
    let Some(entries) = object.get("sessions").and_then(Value::as_array) else {
        return Err(ApiError::bad_request(
            "Invalid export: sessions must be an array",
        ));
    };

    let passphrase_for_key = passphrase.clone();
    let fernet =
        tokio::task::spawn_blocking(move || fernet_from_passphrase(&passphrase_for_key, &salt))
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .map_err(|error| ApiError::internal(error.to_string()))?;
    let mut prepared: Vec<(Option<String>, SessionCreate)> = Vec::new();
    let mut skipped = 0usize;
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            skipped += 1;
            continue;
        };
        let Some(password_enc) = entry.get("password_enc").and_then(Value::as_str) else {
            skipped += 1;
            continue;
        };
        let plaintext = match fernet.decrypt(password_enc) {
            Ok(plaintext) => match String::from_utf8(plaintext) {
                Ok(plaintext) => zeroize::Zeroizing::new(plaintext),
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            },
            Err(_) => {
                return Err(ApiError::bad_request(
                    "Wrong passphrase — could not decrypt passwords",
                ));
            }
        };
        let source_id = entry
            .get("source_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let username = entry
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if name.is_empty() || username.is_empty() {
            skipped += 1;
            continue;
        }
        let port = entry.get("port").and_then(Value::as_i64).unwrap_or(3306);
        let query_limit = entry
            .get("query_limit")
            .and_then(Value::as_i64)
            .unwrap_or(100);
        let selected_databases = entry
            .get("selected_databases")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let session = SessionCreate {
            name,
            host: entry
                .get("host")
                .and_then(Value::as_str)
                .unwrap_or("localhost")
                .to_string(),
            port,
            username,
            password: plaintext.to_string(),
            default_db: entry
                .get("default_db")
                .and_then(Value::as_str)
                .map(str::to_string),
            query_limit,
            ssl_enabled: entry
                .get("ssl_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            selected_databases,
        };
        if !(1..=65535).contains(&session.port) || session.query_limit < 1 {
            skipped += 1;
            continue;
        }
        prepared.push((source_id, session));
    }

    let existing = state.store.list_sessions().await?;
    let mut natural_keys: std::collections::HashSet<(String, String, u16, String)> = existing
        .iter()
        .map(|session| {
            (
                session.name.clone(),
                session.host.clone(),
                session.port,
                session.username.clone(),
            )
        })
        .collect();
    let existing_ids: std::collections::HashSet<String> =
        existing.iter().map(|session| session.id.clone()).collect();
    let mut imported = 0usize;
    for (source_id, session) in prepared {
        if source_id
            .as_ref()
            .is_some_and(|id| existing_ids.contains(id))
        {
            skipped += 1;
            continue;
        }
        let key = (
            session.name.clone(),
            session.host.clone(),
            session.port as u16,
            session.username.clone(),
        );
        if natural_keys.contains(&key) {
            skipped += 1;
            continue;
        }
        match state.store.create_session(&session, None).await {
            Ok(created) => {
                natural_keys.insert(key);
                imported += 1;
                let _ = created;
            }
            Err(_) => skipped += 1,
        }
    }
    Ok(Json(ConfigImportResult { imported, skipped }))
}
