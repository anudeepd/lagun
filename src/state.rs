//! Shared application state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::audit::AuditSink;
use crate::auth::LdapRuntime;
use crate::config::Config;
use crate::crypto::Crypto;
use crate::db::pool::PoolRegistry;
use crate::error::ApiError;
use crate::presence::PresenceRegistry;
use crate::query_registry::QueryRegistry;
use crate::store::Store;

pub struct AppState {
    pub config: Arc<Config>,
    pub store: Store,
    pub crypto: Crypto,
    pub pools: Arc<PoolRegistry>,
    pub presence: Arc<PresenceRegistry>,
    pub queries: Arc<QueryRegistry>,
    pub export_slots: Arc<tokio::sync::Semaphore>,
    pub probe_slots: Arc<tokio::sync::Semaphore>,
    pub probe_windows: parking_lot::Mutex<HashMap<String, Vec<Instant>>>,
    pub analyze_cache: parking_lot::Mutex<HashMap<(String, String, String), Instant>>,
    pub audit: Arc<AuditSink>,
    pub ldap: Option<Arc<LdapRuntime>>,
    #[cfg(feature = "ldap")]
    pub ldap_auth: Option<ldapgate::AuthState>,
    pub ready: AtomicBool,
    pub started: Instant,
    reaper: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
    presence_reaper: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AppState {
    pub async fn new(config: Arc<Config>) -> anyhow::Result<Arc<Self>> {
        let crypto = Crypto::new(config.crypto.clone());
        let store = Store::open(
            &config.db_path,
            crypto.clone(),
            config.sqlite_busy,
            config.sqlite_pool_size,
        )
        .await?;
        let ldap = match config.ldap.clone() {
            Some(ldap_config) => {
                let display_path = ldap_config.config_path.display().to_string();
                let loaded = tokio::task::spawn_blocking(move || LdapRuntime::load(ldap_config))
                    .await
                    .expect("LDAP setup task");
                Some(loaded.map_err(|error| {
                    anyhow::anyhow!("Invalid LAGUN_LDAP_CONFIG at {display_path}: {error}")
                })?)
            }
            None => None,
        };
        #[cfg(feature = "ldap")]
        let ldap_auth = match config.ldap.clone() {
            Some(ldap_config) if !ldap_config.proxy_mode => {
                let display_path = ldap_config.config_path.display().to_string();
                let built =
                    tokio::task::spawn_blocking(move || crate::ldap_gate::build_auth(&ldap_config))
                        .await
                        .expect("LDAP build task");
                Some(built.map_err(|error| {
                    anyhow::anyhow!("Invalid LAGUN_LDAP_CONFIG at {display_path}: {error:#}")
                })?)
            }
            _ => None,
        };
        if let Some(ldap_config) = &config.ldap {
            crate::connections::sync_connections_config(
                ldap_config.connections_config.as_deref(),
                &store,
                &crypto,
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Invalid LAGUN_CONNECTIONS_CONFIG at {}: {error}",
                    ldap_config
                        .connections_config
                        .as_deref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default()
                )
            })?;
        }
        let export_concurrency = config.export_max_concurrency;
        let pools = PoolRegistry::new(config.clone(), store.clone());
        let reaper = pools.start_reaper();
        let presence = PresenceRegistry::new();
        let presence_reaper = {
            let presence = presence.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    interval.tick().await;
                    presence.reap();
                }
            })
        };
        let audit = AuditSink::start(store.clone(), config.clone());
        let export_slots = Arc::new(tokio::sync::Semaphore::new(export_concurrency));
        #[cfg(feature = "test-faults")]
        if std::env::var_os("LAGUN_TEST_CLOSE_EXPORT_SLOTS").is_some() {
            export_slots.close();
        }
        let probe_slots = Arc::new(tokio::sync::Semaphore::new(3));
        #[cfg(feature = "test-faults")]
        if std::env::var_os("LAGUN_TEST_CLOSE_PROBE_SLOTS").is_some() {
            probe_slots.close();
        }
        Ok(Arc::new(Self {
            config,
            store,
            crypto,
            pools,
            presence,
            queries: QueryRegistry::new(),
            export_slots,
            probe_slots,
            probe_windows: parking_lot::Mutex::new(HashMap::new()),
            analyze_cache: parking_lot::Mutex::new(HashMap::new()),
            audit,
            ldap,
            #[cfg(feature = "ldap")]
            ldap_auth,
            ready: AtomicBool::new(true),
            started: Instant::now(),
            reaper: parking_lot::Mutex::new(Some(reaper)),
            presence_reaper: parking_lot::Mutex::new(Some(presence_reaper)),
        }))
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn ldap_enabled(&self) -> bool {
        self.ldap.is_some()
    }

    pub fn ldap_embedded(&self) -> bool {
        #[cfg(feature = "ldap")]
        {
            self.ldap_auth.is_some()
        }
        #[cfg(not(feature = "ldap"))]
        {
            false
        }
    }

    #[cfg(feature = "ldap")]
    pub fn is_admin_user(&self, username: &str) -> bool {
        self.config.ldap.as_ref().is_some_and(|ldap| {
            ldap.admin_users
                .iter()
                .any(|admin| admin.eq_ignore_ascii_case(username.trim()))
        })
    }

    #[cfg(feature = "ldap")]
    pub fn apply_ldap_allowlist(&self, users: &[String]) -> Result<(), String> {
        if let Some(auth) = &self.ldap_auth {
            auth.replace_allowed_users(users)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub fn revoke_ldap_sessions(&self, username: &str) -> usize {
        #[cfg(feature = "ldap")]
        {
            self.ldap_auth
                .as_ref()
                .map(|auth| auth.revoke_user(username))
                .unwrap_or(0)
        }
        #[cfg(not(feature = "ldap"))]
        {
            let _ = username;
            0
        }
    }

    pub fn restore_ldap_user(&self, username: &str) {
        #[cfg(feature = "ldap")]
        if let Some(auth) = &self.ldap_auth {
            auth.sessions().clear_user_revocation(username);
        }
        let _ = username;
    }

    pub async fn shutdown(&self) {
        self.ready.store(false, Ordering::Release);
        for handle in [
            self.reaper.lock().take(),
            self.presence_reaper.lock().take(),
        ]
        .into_iter()
        .flatten()
        {
            handle.abort();
        }
        self.pools.close_all().await;
        self.audit.shutdown().await;
        self.store.close().await;
    }
}

/// The databases a session may touch. `None` means unrestricted.
pub fn effective_scope(session: &crate::models::SessionRead) -> Option<HashSet<String>> {
    let chosen: HashSet<String> = session.selected_databases.iter().cloned().collect();
    let ceiling: HashSet<String> = if session.managed {
        session.managed_selected_databases.iter().cloned().collect()
    } else {
        HashSet::new()
    };
    if ceiling.is_empty() {
        return if chosen.is_empty() {
            None
        } else {
            Some(chosen)
        };
    }
    if chosen.is_empty() {
        Some(ceiling)
    } else {
        Some(chosen.intersection(&ceiling).cloned().collect())
    }
}

pub fn outside_ceiling(session: &crate::models::SessionRead, databases: &[String]) -> Vec<String> {
    if !session.managed {
        return Vec::new();
    }
    let ceiling: HashSet<&String> = session.managed_selected_databases.iter().collect();
    databases
        .iter()
        .filter(|database| !ceiling.contains(database))
        .cloned()
        .collect()
}

pub fn require_db_scope(
    session: &crate::models::SessionRead,
    database: Option<&str>,
) -> Result<(), ApiError> {
    let Some(database) = database.filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    if let Some(scope) = effective_scope(session)
        && !scope.contains(database)
    {
        return Err(ApiError::forbidden(format!(
            "Database '{database}' is not in this connection's allowed databases."
        )));
    }
    Ok(())
}

pub fn filter_databases(
    session: &crate::models::SessionRead,
    databases: Vec<String>,
) -> Vec<String> {
    match effective_scope(session) {
        None => databases,
        Some(scope) => databases
            .into_iter()
            .filter(|database| scope.contains(database))
            .collect(),
    }
}

pub fn is_default_database_in_scope(
    session: &crate::models::SessionRead,
    default_database: Option<&str>,
) -> bool {
    match (default_database, effective_scope(session)) {
        (None, _) => true,
        (Some(database), None) => !database.is_empty(),
        (Some(database), Some(scope)) => database.is_empty() || scope.contains(database),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod scope_tests {
    use super::*;

    fn session(
        selected: &[&str],
        managed: &[&str],
        is_managed: bool,
    ) -> crate::models::SessionRead {
        crate::models::SessionRead {
            id: "s".into(),
            name: "s".into(),
            host: "localhost".into(),
            port: 3306,
            username: "dev".into(),
            default_db: Some("app".into()),
            query_limit: 100,
            ssl_enabled: false,
            selected_databases: selected.iter().map(|value| value.to_string()).collect(),
            managed_selected_databases: managed.iter().map(|value| value.to_string()).collect(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            managed: is_managed,
            is_default: false,
        }
    }

    #[test]
    fn effective_scope_covers_unmanaged_managed_and_intersections() {
        assert_eq!(effective_scope(&session(&[], &[], false)), None);
        assert_eq!(
            effective_scope(&session(&["app"], &[], false)),
            Some(["app".to_string()].into_iter().collect())
        );
        assert_eq!(
            effective_scope(&session(&[], &["app", "other"], true)),
            Some(
                ["app".to_string(), "other".to_string()]
                    .into_iter()
                    .collect()
            )
        );
        assert_eq!(
            effective_scope(&session(&["app", "outside"], &["app"], true)),
            Some(["app".to_string()].into_iter().collect())
        );
        assert_eq!(
            effective_scope(&session(&["app"], &[], true)),
            Some(["app".to_string()].into_iter().collect())
        );
    }

    #[test]
    fn outside_ceiling_and_require_scope_cover_managed_rules() {
        assert!(outside_ceiling(&session(&[], &["app"], false), &["other".into()]).is_empty());
        assert_eq!(
            outside_ceiling(
                &session(&[], &["app"], true),
                &["app".into(), "other".into()]
            ),
            vec!["other".to_string()]
        );
        assert!(require_db_scope(&session(&[], &[], false), None).is_ok());
        assert!(require_db_scope(&session(&[], &[], false), Some("")).is_ok());
        assert!(require_db_scope(&session(&[], &[], false), Some("app")).is_ok());
        assert!(require_db_scope(&session(&["app"], &[], false), Some("app")).is_ok());
        assert!(require_db_scope(&session(&["app"], &[], false), Some("other")).is_err());
    }

    #[test]
    fn filters_and_default_database_checks() {
        let all = session(&[], &[], false);
        assert_eq!(
            filter_databases(&all, vec!["app".into(), "other".into()]),
            vec!["app".to_string(), "other".to_string()]
        );
        let scoped = session(&["app"], &[], false);
        assert_eq!(
            filter_databases(&scoped, vec!["app".into(), "other".into()]),
            vec!["app".to_string()]
        );
        assert!(is_default_database_in_scope(&all, None));
        assert!(is_default_database_in_scope(&all, Some("app")));
        assert!(!is_default_database_in_scope(&all, Some("")));
        assert!(is_default_database_in_scope(&scoped, None));
        assert!(is_default_database_in_scope(&scoped, Some("app")));
        assert!(is_default_database_in_scope(&scoped, Some("")));
        assert!(!is_default_database_in_scope(&scoped, Some("other")));
    }

    #[cfg(feature = "ldap")]
    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    #[cfg(feature = "ldap")]
    impl EnvGuard {
        fn new() -> Self {
            Self(Vec::new())
        }

        fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
            self.0.push((key, std::env::var_os(key)));
            unsafe { std::env::set_var(key, value) };
        }

        fn unset(&mut self, key: &'static str) {
            self.0.push((key, std::env::var_os(key)));
            unsafe { std::env::remove_var(key) };
        }
    }

    #[cfg(feature = "ldap")]
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.0.drain(..) {
                match value {
                    Some(value) => unsafe { std::env::set_var(key, value) },
                    None => unsafe { std::env::remove_var(key) },
                }
            }
        }
    }

    #[cfg(feature = "ldap")]
    #[tokio::test]
    #[serial_test::serial]
    async fn invalid_embedded_ldap_config_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let ldap_path = directory.path().join("ldapgate.yaml");
        std::fs::write(
            &ldap_path,
            "ldap:\n  url: ldaps://ldap.example.com:636\n  base_dn: dc=example,dc=com\n",
        )
        .unwrap();
        let mut guard = EnvGuard::new();
        guard.set("HOME", directory.path());
        guard.set("LAGUN_DB", directory.path().join("lagun.db"));
        guard.set("LAGUN_LDAP_CONFIG", &ldap_path);
        guard.set("LAGUN_DISABLE_KEYRING", "1");
        guard.unset("LAGUN_LDAP_PROXY_MODE");
        let config = Config::from_env().unwrap();
        let error = AppState::new(Arc::new(config))
            .await
            .err()
            .expect("invalid LDAP config must fail")
            .to_string();
        assert!(
            error.to_string().contains("Invalid LAGUN_LDAP_CONFIG"),
            "{error}"
        );
    }

    #[cfg(feature = "ldap")]
    #[tokio::test]
    #[serial_test::serial]
    async fn apply_ldap_allowlist_without_embedded_auth_is_a_no_op() {
        let directory = tempfile::tempdir().unwrap();
        let mut guard = EnvGuard::new();
        guard.set("HOME", directory.path());
        guard.set("USERPROFILE", directory.path());
        guard.set("LAGUN_DB", directory.path().join("lagun.db"));
        guard.set("LAGUN_DISABLE_KEYRING", "1");
        guard.unset("LAGUN_CONNECTIONS_CONFIG");
        guard.unset("LAGUN_LDAP_CONFIG");
        guard.unset("LAGUN_LDAP_PROXY_MODE");
        let config = Config::from_env().unwrap();
        let state = AppState::new(Arc::new(config)).await.unwrap();
        state.apply_ldap_allowlist(&["alice".to_string()]).unwrap();
        state.shutdown().await;
    }
}
