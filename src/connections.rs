//! Server-managed connection profiles from `connections.yaml`.

use std::path::Path;

use serde::Deserialize;
use zeroize::Zeroizing;

use crate::crypto::Crypto;
use crate::store::{ManagedProfile, Store};

#[derive(Debug, Deserialize)]
struct ConnectionsFile {
    #[serde(default)]
    connections: Vec<ConnectionEntry>,
}

#[derive(Debug, Deserialize)]
struct ConnectionEntry {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<serde_yaml::Value>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password_env: Option<String>,
    #[serde(default)]
    default_db: Option<String>,
    #[serde(default)]
    query_limit: Option<serde_yaml::Value>,
    #[serde(default)]
    ssl_enabled: Option<bool>,
    #[serde(default)]
    default: Option<bool>,
    #[serde(default)]
    allowed_users: Option<Vec<String>>,
    #[serde(default)]
    selected_databases: Option<Vec<String>>,
}

pub async fn sync_connections_config(
    path: Option<&Path>,
    store: &Store,
    crypto: &Crypto,
) -> anyhow::Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    let raw = tokio::fs::read_to_string(path)
        .await
        .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
    let file: ConnectionsFile =
        serde_yaml::from_str(&raw).map_err(|error| anyhow::anyhow!("invalid YAML: {error}"))?;
    for entry in file.connections {
        let key = entry.id.filter(|value| !value.is_empty()).ok_or_else(|| {
            anyhow::anyhow!("each connection needs id, password_env, and allowed_users")
        })?;
        let password_env = entry
            .password_env
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("each connection needs id, password_env, and allowed_users")
            })?;
        let users = entry.allowed_users.ok_or_else(|| {
            anyhow::anyhow!("each connection needs id, password_env, and allowed_users")
        })?;
        let selected_databases: Vec<String> = entry
            .selected_databases
            .unwrap_or_default()
            .into_iter()
            .filter(|name| !name.is_empty())
            .collect();
        if selected_databases.is_empty() {
            tracing::warn!(
                connection = %key,
                "connections.yaml: connection has no selected_databases allowlist, so every non-system schema it can reach is available to its users"
            );
        }
        let password = std::env::var(&password_env)
            .map_err(|_| anyhow::anyhow!("environment variable {password_env:?} is not set"))?;
        let password = Zeroizing::new(password);
        let encrypted = crypto
            .encrypt_password(password.as_str())
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let port = parse_int(entry.port.as_ref(), 3306)
            .map_err(|_| anyhow::anyhow!("connection {key:?}: port must be an integer"))?;
        let query_limit = parse_int(entry.query_limit.as_ref(), 100)
            .map_err(|_| anyhow::anyhow!("connection {key:?}: query_limit must be an integer"))?;
        let profile = ManagedProfile {
            key: key.clone(),
            name: entry.name.unwrap_or_else(|| key.clone()),
            host: entry.host.unwrap_or_else(|| "localhost".to_string()),
            port,
            username: entry.username.unwrap_or_default(),
            password_enc: encrypted,
            default_db: entry.default_db,
            query_limit,
            ssl_enabled: entry.ssl_enabled.unwrap_or(false),
            is_default: entry.default.unwrap_or(false),
            selected_databases,
            allowed_users: users
                .into_iter()
                .map(|user| user.trim().to_string())
                .filter(|user| !user.is_empty())
                .collect(),
        };
        store
            .upsert_managed_session(&profile)
            .await
            .map_err(|error| anyhow::anyhow!("connection {key:?}: {error}"))?;
    }
    Ok(())
}

fn parse_int(value: Option<&serde_yaml::Value>, default: i64) -> Result<i64, ()> {
    let Some(value) = value else {
        return Ok(default);
    };
    if let Some(number) = value.as_i64() {
        return Ok(number);
    }
    if let Some(text) = value.as_str() {
        return text.trim().parse::<i64>().map_err(|_| ());
    }
    Err(())
}
