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
    port: Option<serde_norway::Value>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password_env: Option<String>,
    #[serde(default)]
    default_db: Option<String>,
    #[serde(default)]
    query_limit: Option<serde_norway::Value>,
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
        serde_norway::from_str(&raw).map_err(|error| anyhow::anyhow!("invalid YAML: {error}"))?;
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
            const NO_ALLOWLIST: &str = "connections.yaml: connection has no selected_databases allowlist, so every non-system schema it can reach is available to its users";
            tracing::warn!(connection = %key, message = NO_ALLOWLIST);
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

fn parse_int(value: Option<&serde_norway::Value>, default: i64) -> Result<i64, ()> {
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::time::Duration;

    use serial_test::serial;

    const PASSWORD_ENV: &str = "LAGUN_TEST_CONNECTION_PASSWORD";

    struct EnvGuard {
        saved: Option<OsString>,
    }

    impl EnvGuard {
        fn capture() -> Self {
            Self {
                saved: std::env::var_os(PASSWORD_ENV),
            }
        }

        fn set(&self, value: &str) {
            unsafe { std::env::set_var(PASSWORD_ENV, value) };
        }

        fn clear(&self) {
            unsafe { std::env::remove_var(PASSWORD_ENV) };
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.saved {
                Some(value) => unsafe { std::env::set_var(PASSWORD_ENV, value) },
                None => unsafe { std::env::remove_var(PASSWORD_ENV) },
            }
        }
    }

    async fn test_store(directory: &Path) -> Store {
        let crypto = Crypto::new(crate::config::CryptoConfig {
            keyring_service: "lagun-connections-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: directory.join("master.key"),
            disable_keyring: true,
        });
        Store::open(
            &directory.join("lagun.db"),
            crypto,
            Duration::from_millis(10),
            1,
        )
        .await
        .unwrap()
    }

    fn crypto(directory: &Path) -> Crypto {
        Crypto::new(crate::config::CryptoConfig {
            keyring_service: "lagun-connections-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: directory.join("master.key"),
            disable_keyring: true,
        })
    }

    #[tokio::test]
    async fn missing_path_is_a_no_op() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        sync_connections_config(None, &store, &crypto(directory.path()))
            .await
            .unwrap();
        assert!(store.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn profiles_are_upserted_with_defaults_and_scopes() {
        let guard = EnvGuard::capture();
        guard.set("secret");
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        let path = directory.path().join("connections.yaml");
        std::fs::write(
            &path,
            format!(
                "connections:\n  - id: shared\n    name: Shared\n    host: db.internal\n    port: 3308\n    username: dev\n    password_env: {PASSWORD_ENV}\n    default_db: app\n    query_limit: 42\n    ssl_enabled: true\n    default: true\n    allowed_users: [' alice ', '', bob]\n    selected_databases: [app, '', other]\n  - id: minimal\n    password_env: {PASSWORD_ENV}\n    allowed_users: [carol]\n"
            ),
        )
        .unwrap();
        sync_connections_config(Some(&path), &store, &crypto(directory.path()))
            .await
            .unwrap();

        let sessions = store.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 2);
        let shared = sessions
            .iter()
            .find(|session| session.name == "Shared")
            .unwrap();
        assert_eq!(shared.host, "db.internal");
        assert_eq!(shared.port, 3308);
        assert_eq!(shared.username, "dev");
        assert_eq!(shared.default_db.as_deref(), Some("app"));
        assert_eq!(shared.query_limit, 42);
        assert!(shared.ssl_enabled);
        assert!(shared.is_default);
        assert_eq!(shared.managed_selected_databases, ["app", "other"]);
        assert!(shared.managed);
        let password = store
            .get_session_password(&shared.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(password, "secret");

        let minimal = sessions
            .iter()
            .find(|session| session.name == "minimal")
            .unwrap();
        assert_eq!(minimal.host, "localhost");
        assert_eq!(minimal.port, 3306);
        assert_eq!(minimal.username, "");
        assert_eq!(minimal.query_limit, 100);
        assert!(!minimal.ssl_enabled);
        assert!(!minimal.is_default);
        assert!(minimal.managed_selected_databases.is_empty());

        // A second sync updates the same managed rows instead of duplicating.
        std::fs::write(
            &path,
            format!(
                "connections:\n  - id: shared\n    name: Renamed\n    port: '3309'\n    query_limit: '50'\n    password_env: {PASSWORD_ENV}\n    allowed_users: []\n"
            ),
        )
        .unwrap();
        sync_connections_config(Some(&path), &store, &crypto(directory.path()))
            .await
            .unwrap();
        let sessions = store.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 2);
        let shared = sessions
            .iter()
            .find(|session| session.name == "Renamed")
            .unwrap();
        assert_eq!(shared.port, 3309);
        assert_eq!(shared.query_limit, 50);
        assert!(
            store
                .list_sessions_for_user("alice")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    #[serial]
    async fn invalid_files_and_entries_report_actionable_errors() {
        let guard = EnvGuard::capture();
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        let path = directory.path().join("connections.yaml");
        let crypto = crypto(directory.path());
        guard.set("secret");

        let cases = [
            ("connections: [", "invalid YAML"),
            (
                "connections:\n  - password_env: LAGUN_TEST_CONNECTION_PASSWORD\n    allowed_users: []\n",
                "needs id",
            ),
            (
                "connections:\n  - id: ''\n    password_env: LAGUN_TEST_CONNECTION_PASSWORD\n    allowed_users: []\n",
                "needs id",
            ),
            (
                "connections:\n  - id: one\n    allowed_users: []\n",
                "needs id",
            ),
            (
                "connections:\n  - id: one\n    password_env: ''\n    allowed_users: []\n",
                "needs id",
            ),
            (
                "connections:\n  - id: one\n    password_env: LAGUN_TEST_CONNECTION_PASSWORD\n",
                "needs id",
            ),
            (
                "connections:\n  - id: one\n    password_env: LAGUN_TEST_CONNECTION_PASSWORD\n    allowed_users: []\n    port: nope\n",
                "port must be an integer",
            ),
            (
                "connections:\n  - id: one\n    password_env: LAGUN_TEST_CONNECTION_PASSWORD\n    allowed_users: []\n    query_limit: [1]\n",
                "query_limit must be an integer",
            ),
        ];
        for (contents, expected) in cases {
            std::fs::write(&path, contents).unwrap();
            let error = sync_connections_config(Some(&path), &store, &crypto)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{contents}: {error}");
        }

        guard.clear();
        std::fs::write(
            &path,
            "connections:\n  - id: one\n    password_env: LAGUN_TEST_CONNECTION_PASSWORD\n    allowed_users: []\n",
        )
        .unwrap();
        let error = sync_connections_config(Some(&path), &store, &crypto)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("is not set"), "{error}");

        guard.set("secret");
        std::fs::write(
            &path,
            "connections:\n  - id: one\n    password_env: LAGUN_TEST_CONNECTION_PASSWORD\n    allowed_users: []\n    port: 1.5\n",
        )
        .unwrap();
        let error = sync_connections_config(Some(&path), &store, &crypto)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("port must be an integer"), "{error}");

        std::fs::write(
            &path,
            "connections:\n  - id: one\n    password_env: LAGUN_TEST_CONNECTION_PASSWORD\n    allowed_users: []\n    query_limit: true\n",
        )
        .unwrap();
        let error = sync_connections_config(Some(&path), &store, &crypto)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("query_limit must be an integer"), "{error}");

        // A missing file is reported with its path.
        std::fs::remove_file(&path).unwrap();
        let error = sync_connections_config(Some(&path), &store, &crypto)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("connections.yaml"), "{error}");
    }

    #[tokio::test]
    #[serial]
    async fn encryption_and_store_failures_are_reported() {
        let guard = EnvGuard::capture();
        guard.set("secret");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connections.yaml");
        std::fs::write(
            &path,
            "connections:\n  - id: one\n    password_env: LAGUN_TEST_CONNECTION_PASSWORD\n    allowed_users: []\n",
        )
        .unwrap();
        let store = test_store(directory.path()).await;
        let key_directory = directory.path().join("key-dir");
        std::fs::create_dir(&key_directory).unwrap();
        let broken = Crypto::new(crate::config::CryptoConfig {
            keyring_service: "unused".into(),
            keyring_account: "unused".into(),
            fallback_key_path: key_directory,
            disable_keyring: true,
        });
        let error = sync_connections_config(Some(&path), &store, &broken)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("master key"), "{error}");

        let crypto = crypto(directory.path());
        store.close().await;
        let error = sync_connections_config(Some(&path), &store, &crypto)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("connection \"one\""), "{error}");
    }

    #[test]
    fn integers_accept_numbers_and_strings() {
        assert_eq!(parse_int(None, 7).unwrap(), 7);
        assert_eq!(
            parse_int(Some(&serde_norway::Value::Number(3.into())), 7).unwrap(),
            3
        );
        assert_eq!(
            parse_int(Some(&serde_norway::Value::String(" 9 ".into())), 7).unwrap(),
            9
        );
        assert!(parse_int(Some(&serde_norway::Value::String("x".into())), 7).is_err());
        assert!(parse_int(Some(&serde_norway::Value::Bool(true)), 7).is_err());
    }
}
