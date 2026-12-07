//! Live query registry used for cancellation and the admin console.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use chrono::{SecondsFormat, Utc};
use dashmap::DashMap;
use parking_lot::Mutex;

use crate::db::pool::PoolRegistry;
use crate::models::{ActiveQuery, QueryKillResult};

#[derive(Debug)]
pub struct RegisteredQuery {
    pub session_id: String,
    pub execution_id: String,
    pub username: String,
    pub database: Option<String>,
    pub tab_id: Option<String>,
    pub sql: String,
    pub started_at: String,
    started: Instant,
    pub kind: String,
    thread_id: Mutex<Option<u32>>,
    cancelled: AtomicBool,
    notify: tokio::sync::Notify,
}

impl RegisteredQuery {
    pub fn set_thread(&self, thread_id: u32) -> bool {
        *self.thread_id.lock() = Some(thread_id);
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn cancel_flag(&self) -> bool {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_one();
        self.cancelled.load(Ordering::Acquire)
    }

    /// Resolves when this execution is cancelled, including cancellation while
    /// the request is still queued for a pooled connection.
    pub async fn wait_cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        self.notify.notified().await;
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn thread(&self) -> Option<u32> {
        *self.thread_id.lock()
    }

    fn to_admin(&self) -> ActiveQuery {
        ActiveQuery {
            session_id: self.session_id.clone(),
            execution_id: self.execution_id.clone(),
            username: self.username.clone(),
            database: self.database.clone(),
            tab_id: self.tab_id.clone(),
            sql: self.sql.clone(),
            started_at: self.started_at.clone(),
            elapsed_ms: (self.started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
            state: if self.thread().is_some() {
                "running".to_string()
            } else {
                "queued".to_string()
            },
            kind: self.kind.clone(),
        }
    }
}

#[derive(Default)]
pub struct QueryRegistry {
    entries: DashMap<String, Arc<RegisteredQuery>>,
}

impl QueryRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    #[allow(clippy::too_many_arguments, clippy::result_unit_err)]
    pub fn begin(
        &self,
        session_id: &str,
        execution_id: Option<&str>,
        username: &str,
        database: Option<String>,
        tab_id: Option<String>,
        sql: &str,
        kind: &str,
    ) -> Result<(Arc<RegisteredQuery>, String), ()> {
        let tracking_id = execution_id
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("auto-{}", uuid::Uuid::new_v4()));
        let key = format!("{session_id}:{tracking_id}");
        let query = Arc::new(RegisteredQuery {
            session_id: session_id.to_string(),
            execution_id: tracking_id,
            username: username.to_string(),
            database,
            tab_id,
            sql: sql.to_string(),
            started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
            started: Instant::now(),
            kind: kind.to_string(),
            thread_id: Mutex::new(None),
            cancelled: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        });
        match self.entries.entry(key.clone()) {
            dashmap::mapref::entry::Entry::Occupied(_) => Err(()),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(query.clone());
                Ok((query, key))
            }
        }
    }

    pub fn finish(&self, key: &str) {
        self.entries.remove(key);
    }

    pub fn list(&self) -> Vec<ActiveQuery> {
        self.entries
            .iter()
            .map(|entry| entry.value().to_admin())
            .collect()
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    pub fn has_session(&self, session_id: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.value().session_id == session_id)
    }

    pub fn has_bulk(&self, session_id: &str) -> bool {
        self.entries.iter().any(|entry| {
            let query = entry.value();
            query.session_id == session_id && query.kind == "bulk"
        })
    }

    pub fn has_execution(&self, session_id: &str, execution_id: &str) -> bool {
        self.entries.iter().any(|entry| {
            let query = entry.value();
            query.session_id == session_id && query.execution_id == execution_id
        })
    }

    pub async fn cancel_execution(
        &self,
        pools: &PoolRegistry,
        session_id: &str,
        execution_id: &str,
        username: Option<&str>,
    ) -> QueryKillResult {
        let matches: Vec<Arc<RegisteredQuery>> = self
            .entries
            .iter()
            .filter(|entry| {
                let query = entry.value();
                query.session_id == session_id
                    && query.execution_id == execution_id
                    && username.is_none_or(|name| query.username == name)
            })
            .map(|entry| entry.value().clone())
            .collect();
        self.cancel_matches(pools, matches).await
    }

    pub async fn cancel_session(
        &self,
        pools: &PoolRegistry,
        session_id: &str,
        username: Option<&str>,
    ) -> QueryKillResult {
        let matches: Vec<Arc<RegisteredQuery>> = self
            .entries
            .iter()
            .filter(|entry| {
                let query = entry.value();
                query.session_id == session_id && username.is_none_or(|name| query.username == name)
            })
            .map(|entry| entry.value().clone())
            .collect();
        self.cancel_matches(pools, matches).await
    }

    async fn cancel_matches(
        &self,
        pools: &PoolRegistry,
        matches: Vec<Arc<RegisteredQuery>>,
    ) -> QueryKillResult {
        for query in matches {
            query.cancel_flag();
            if let Some(thread_id) = query.thread()
                && let Err(error) = pools.kill_thread(&query.session_id, thread_id).await
            {
                return QueryKillResult {
                    ok: false,
                    error: Some(error),
                };
            }
        }
        QueryKillResult {
            ok: true,
            error: None,
        }
    }

    pub fn has_cancelled(&self, query: &RegisteredQuery) -> bool {
        query.is_cancelled()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn begin(
        registry: &QueryRegistry,
        session: &str,
        id: Option<&str>,
        kind: &str,
    ) -> (Arc<RegisteredQuery>, String) {
        registry
            .begin(
                session,
                id,
                "alice",
                Some("db".into()),
                Some("tab".into()),
                "SELECT 1",
                kind,
            )
            .unwrap()
    }

    #[tokio::test]
    async fn queries_are_registered_deduplicated_and_listed() {
        let registry = QueryRegistry::new();
        let (query, key) = begin(&registry, "s1", Some("exec"), "query");
        assert_eq!(query.execution_id, "exec");
        assert_eq!(query.thread(), None);
        assert_eq!(registry.count(), 1);
        assert!(registry.has_session("s1"));
        assert!(!registry.has_session("s2"));
        assert!(registry.has_execution("s1", "exec"));
        assert!(!registry.has_execution("s1", "other"));
        assert!(!registry.has_execution("s2", "exec"));
        assert!(!registry.has_bulk("s1"));

        let list = registry.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].state, "queued");
        assert_eq!(list[0].username, "alice");
        assert_eq!(list[0].database.as_deref(), Some("db"));
        assert_eq!(list[0].tab_id.as_deref(), Some("tab"));
        assert_eq!(list[0].sql, "SELECT 1");
        assert_eq!(list[0].kind, "query");
        assert!(list[0].elapsed_ms >= 0.0);

        // The same execution id cannot be registered twice.
        assert!(
            registry
                .begin("s1", Some("exec"), "alice", None, None, "SELECT 1", "query")
                .is_err()
        );
        // Empty ids use a generated tracking id.
        let (auto, auto_key) = begin(&registry, "s1", Some(""), "bulk");
        assert!(auto.execution_id.starts_with("auto-"));
        assert_ne!(auto_key, key);
        assert!(registry.has_bulk("s1"));
        assert!(registry.has_bulk("s1"));
        // No execution id also generates a tracking id.
        let (generated, _) = begin(&registry, "s2", None, "query");
        assert!(generated.execution_id.starts_with("auto-"));
        assert_eq!(registry.count(), 3);

        registry.finish(&key);
        assert_eq!(registry.count(), 2);
        registry.finish(&auto_key);
        assert!(!registry.has_bulk("s1"));
    }

    #[tokio::test]
    async fn cancellation_sets_flags_and_handles_missing_matches() {
        let registry = QueryRegistry::new();
        let (query, key) = begin(&registry, "s1", Some("exec"), "query");
        assert!(!query.is_cancelled());
        assert!(!registry.has_cancelled(&query));
        assert!(!query.set_thread(7));
        assert_eq!(query.thread(), Some(7));
        assert_eq!(registry.list()[0].state, "running");
        let pools = dummy_pools().await;

        // No match by id, session, or username is still a successful no-op.
        let result = registry
            .cancel_execution(&pools, "s1", "missing", Some("alice"))
            .await;
        assert!(result.ok);
        assert!(!query.is_cancelled());
        // Matching id but wrong user does not cancel.
        let result = registry
            .cancel_execution(&pools, "s1", "exec", Some("bob"))
            .await;
        assert!(result.ok);
        assert!(!query.is_cancelled());
        // A different session id does not match either.
        let result = registry.cancel_execution(&pools, "s9", "exec", None).await;
        assert!(result.ok);
        assert!(!query.is_cancelled());

        // A match without a thread cannot signal the database but is cancelled.
        let (queued, _) = begin(&registry, "s2", Some("queued"), "query");
        let result = registry.cancel_session(&pools, "s2", None).await;
        assert!(result.ok);
        assert!(queued.is_cancelled());
        assert!(registry.has_cancelled(&queued));

        // wait_cancelled returns immediately once the flag is set.
        queued.wait_cancelled().await;

        // A cancellation whose control connection cannot be opened reports the
        // pool error instead of claiming success.
        let (broken, _) = begin(&registry, "s4", Some("broken"), "query");
        broken.set_thread(1);
        let result = registry.cancel_session(&pools, "s4", None).await;
        assert!(!result.ok, "{result:?}");
        assert!(result.error.is_some());

        // A queued query waiting for cancellation wakes on cancel_flag.
        let (waiting, _) = begin(&registry, "s3", Some("waiting"), "query");
        let waiter = tokio::spawn({
            let waiting = waiting.clone();
            async move { waiting.wait_cancelled().await }
        });
        tokio::task::yield_now().await;
        assert!(waiting.cancel_flag());
        waiter.await.unwrap();

        registry.finish(&key);
    }

    async fn dummy_pools() -> Arc<PoolRegistry> {
        // cancel_matches only consults the registry when a thread id is set, so
        // these cancellations never touch the pool. A registry is still needed
        // for the type.
        let directory = tempfile::tempdir().unwrap().keep();
        let crypto = crate::crypto::Crypto::new(crate::config::CryptoConfig {
            keyring_service: "unused".into(),
            keyring_account: "unused".into(),
            fallback_key_path: directory.join("master.key"),
            disable_keyring: true,
        });
        let store = crate::store::Store::open(
            &directory.join("lagun.db"),
            crypto,
            std::time::Duration::from_millis(10),
            1,
        )
        .await
        .unwrap();
        let config = std::sync::Arc::new(crate::config::Config {
            db_path: directory.join("lagun.db"),
            sqlite_busy: std::time::Duration::from_millis(1),
            sqlite_pool_size: 1,
            audit_warning_interval: std::time::Duration::ZERO,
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
            ldap: None,
            log_file: None,
            dev: false,
            static_dir: None,
            crypto: crate::config::CryptoConfig {
                keyring_service: "unused".into(),
                keyring_account: "unused".into(),
                fallback_key_path: std::path::PathBuf::from("unused"),
                disable_keyring: true,
            },
        });
        crate::db::pool::PoolRegistry::new(config, store)
    }
}
