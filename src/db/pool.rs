//! Per-saved-connection MySQL pool registry with global backpressure.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder, Pool, PoolConstraints, PoolOpts, SslOpts};
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zeroize::Zeroizing;

use crate::config::Config;
use crate::error::{DatabaseCapacityError, DatabaseConnectionError};
use crate::store::Store;

#[derive(Clone)]
pub struct SessionSpec {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Zeroizing<String>,
    pub default_db: Option<String>,
    pub ssl_enabled: bool,
}

impl SessionSpec {
    pub fn from_session(session: &crate::models::SessionRead, password: String) -> Self {
        Self {
            id: session.id.clone(),
            name: session.name.clone(),
            host: session.host.clone(),
            port: session.port,
            username: session.username.clone(),
            password: Zeroizing::new(password),
            default_db: session.default_db.clone().filter(|db| !db.is_empty()),
            ssl_enabled: session.ssl_enabled,
        }
    }

    fn opts(&self, config: &Config) -> Opts {
        let max_packet = config
            .bulk_max_statement_bytes
            .max(config.import_max_statement_bytes);
        let mut builder = OptsBuilder::default()
            .ip_or_hostname(self.host.clone())
            .tcp_port(self.port)
            .user(Some(self.username.clone()))
            .pass(Some(self.password.as_str().to_string()))
            .db_name(self.default_db.clone())
            .prefer_socket(false)
            .client_found_rows(true)
            .stmt_cache_size(Some(0usize))
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .max_allowed_packet(Some(max_packet.max(16 * 1024 * 1024)));
        if self.ssl_enabled {
            builder = builder.ssl_opts(SslOpts::default());
        }
        let constraints = PoolConstraints::new(0, config.pool_max_size)
            .unwrap_or(PoolConstraints::new(0, 10).expect("valid default pool constraints"));
        let pool_opts = PoolOpts::default()
            .with_constraints(constraints)
            .with_inactive_connection_ttl(config.pool_idle)
            .with_ttl_check_interval(config.pool_reap_interval)
            .with_abs_conn_ttl(Some(Duration::from_secs(1800)));
        builder.pool_opts(pool_opts).into()
    }
}

/// Connection options for a one-off probe. `ssl` uses the platform roots and
/// verifies the server certificate, matching Python's `create_default_context`.
pub fn probe_opts(host: &str, port: u16, username: &str, password: &str, ssl: bool) -> Opts {
    let mut builder = OptsBuilder::default()
        .ip_or_hostname(host.to_string())
        .tcp_port(port)
        .user(Some(username.to_string()))
        .pass(Some(password.to_string()))
        .prefer_socket(false)
        .client_found_rows(true)
        .stmt_cache_size(Some(0usize))
        .tcp_keepalive(Some(Duration::from_secs(60)));
    if ssl {
        builder = builder.ssl_opts(SslOpts::default());
    }
    builder.into()
}

pub struct ManagedPool {
    pub spec: SessionSpec,
    control_opts: Opts,
    pool: Pool,
    active: AtomicUsize,
    active_ids: Mutex<HashSet<u32>>,
    verified: Mutex<std::collections::HashMap<u32, Instant>>,
    last_used_millis: AtomicU64,
    closing: AtomicBool,
}

impl ManagedPool {
    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub fn host(&self) -> &str {
        &self.spec.host
    }

    pub fn port(&self) -> u16 {
        self.spec.port
    }

    pub fn username(&self) -> &str {
        &self.spec.username
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    pub fn touch(&self) {
        self.last_used_millis.store(now_millis(), Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        let last = self.last_used_millis.load(Ordering::Relaxed);
        Duration::from_millis(now_millis().saturating_sub(last))
    }

    fn closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub struct Lease {
    pub pool: Arc<ManagedPool>,
    conn: Option<Conn>,
    thread_id: u32,
    _permit: OwnedSemaphorePermit,
}

impl Lease {
    pub fn conn(&mut self) -> &mut Conn {
        self.conn.as_mut().expect("lease connection present")
    }

    pub fn thread_id(&self) -> u32 {
        self.thread_id
    }

    pub async fn disconnect(mut self) {
        let conn = self.conn.take().expect("lease connection present");
        let _ = conn.disconnect().await;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.pool.active.fetch_sub(1, Ordering::Relaxed);
        self.pool.active_ids.lock().remove(&self.thread_id);
        self.pool.touch();
    }
}

pub struct PoolRegistry {
    config: Arc<Config>,
    store: Store,
    pools: DashMap<String, Arc<ManagedPool>>,
    locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    global: Arc<Semaphore>,
    shutting_down: AtomicBool,
}

impl PoolRegistry {
    pub fn new(config: Arc<Config>, store: Store) -> Arc<Self> {
        let global = Arc::new(Semaphore::new(config.global_connection_limit));
        #[cfg(feature = "test-faults")]
        if std::env::var_os("LAGUN_TEST_CLOSE_GLOBAL_SLOTS").is_some() {
            global.close();
        }
        Arc::new(Self {
            config,
            store,
            pools: DashMap::new(),
            locks: DashMap::new(),
            global,
            shutting_down: AtomicBool::new(false),
        })
    }

    pub async fn get_pool(
        &self,
        session_id: &str,
        acting: Option<&str>,
    ) -> Result<Arc<ManagedPool>, DatabaseConnectionError> {
        if let Some(pool) = self.pools.get(session_id)
            && !pool.closing()
        {
            return Ok(pool.clone());
        }
        #[cfg(feature = "test-faults")]
        if let Ok(millis) = std::env::var("LAGUN_TEST_POOL_LOCK_DELAY_MS")
            && let Ok(millis) = millis.parse::<u64>()
        {
            tokio::time::sleep(Duration::from_millis(millis)).await;
        }
        let lock = self
            .locks
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;
        if let Some(pool) = self.pools.get(session_id)
            && !pool.closing()
        {
            return Ok(pool.clone());
        }
        let session = self
            .store
            .get_session(session_id, acting)
            .await
            .map_err(|error| DatabaseConnectionError {
                session_name: session_id.to_string(),
                host: String::new(),
                port: 0,
                username: String::new(),
                cause: error.to_string(),
            })?
            .ok_or_else(|| DatabaseConnectionError {
                session_name: session_id.to_string(),
                host: String::new(),
                port: 0,
                username: String::new(),
                cause: "Session not found".to_string(),
            })?;
        crate::db::net::require_host_allowed(&self.config, &session.host).map_err(|error| {
            DatabaseConnectionError {
                session_name: session.name.clone(),
                host: session.host.clone(),
                port: session.port,
                username: session.username.clone(),
                cause: error.to_string(),
            }
        })?;
        let password = self
            .store
            .get_session_password(session_id)
            .await
            .map_err(|error| DatabaseConnectionError {
                session_name: session.name.clone(),
                host: session.host.clone(),
                port: session.port,
                username: session.username.clone(),
                cause: error.to_string(),
            })?
            .unwrap_or_default();
        let spec = SessionSpec::from_session(&session, password);
        let opts = spec.opts(&self.config);
        let mut control_spec = spec.clone();
        control_spec.default_db = None;
        let control_opts = control_spec.opts(&self.config);
        let managed = Arc::new(ManagedPool {
            spec,
            control_opts,
            pool: Pool::new(opts),
            active: AtomicUsize::new(0),
            active_ids: Mutex::new(HashSet::new()),
            verified: Mutex::new(std::collections::HashMap::new()),
            last_used_millis: AtomicU64::new(now_millis()),
            closing: AtomicBool::new(false),
        });
        self.pools.insert(session_id.to_string(), managed.clone());
        Ok(managed)
    }

    pub async fn acquire(
        &self,
        session_id: &str,
        acting: Option<&str>,
    ) -> Result<Lease, AcquireError> {
        let pool = self.get_pool(session_id, acting).await?;
        #[cfg(feature = "test-faults")]
        if std::env::var_os("LAGUN_TEST_CLOSING_POOL").is_some() {
            pool.closing.store(true, Ordering::Release);
        }
        if pool.closing() {
            return Err(AcquireError::Capacity);
        }
        let permit = tokio::time::timeout(
            self.config.acquire_timeout,
            self.global.clone().acquire_owned(),
        )
        .await
        .map_err(|_| AcquireError::Capacity)?
        .map_err(|_| AcquireError::Capacity)?;
        let conn = self.checkout(&pool).await?;
        let thread_id = conn.id();
        pool.active.fetch_add(1, Ordering::Relaxed);
        pool.active_ids.lock().insert(thread_id);
        pool.touch();
        Ok(Lease {
            pool,
            conn: Some(conn),
            thread_id,
            _permit: permit,
        })
    }

    async fn checkout(&self, pool: &ManagedPool) -> Result<Conn, AcquireError> {
        let mut conn = self.checkout_once(pool).await?;
        if !self.connection_verified(pool, &mut conn).await {
            let _ = conn.disconnect().await;
            conn = self.checkout_once(pool).await?;
            if !self.connection_verified(pool, &mut conn).await {
                let _ = conn.disconnect().await;
                return Err(AcquireError::Connection(DatabaseConnectionError {
                    session_name: pool.name().to_string(),
                    host: pool.host().to_string(),
                    port: pool.port(),
                    username: pool.username().to_string(),
                    cause: "The server closed the pooled connection".to_string(),
                }));
            }
        }
        Ok(conn)
    }

    async fn checkout_once(&self, pool: &ManagedPool) -> Result<Conn, DatabaseConnectionError> {
        tokio::time::timeout(self.config.acquire_timeout, pool.pool.get_conn())
            .await
            .map_err(|_| DatabaseConnectionError {
                session_name: pool.name().to_string(),
                host: pool.host().to_string(),
                port: pool.port(),
                username: pool.username().to_string(),
                cause: "Timed out waiting for a pooled connection".to_string(),
            })?
            .map_err(|error| DatabaseConnectionError {
                session_name: pool.name().to_string(),
                host: pool.host().to_string(),
                port: pool.port(),
                username: pool.username().to_string(),
                cause: error.to_string(),
            })
    }

    /// Ping a reused connection at most once per health-check interval. A
    /// stale connection then fails once, is discarded, and a fresh one is
    /// retried before the request is failed.
    async fn connection_verified(&self, pool: &ManagedPool, conn: &mut Conn) -> bool {
        let interval = self.config.db_healthcheck_interval;
        if interval.is_zero() {
            return true;
        }
        let id = conn.id();
        let recent = {
            let verified = pool.verified.lock();
            verified
                .get(&id)
                .is_some_and(|verified_at| verified_at.elapsed() < interval)
        };
        if recent {
            return true;
        }
        #[cfg(feature = "test-faults")]
        let healthy = if std::env::var_os("LAGUN_TEST_UNHEALTHY_ONCE").is_some() {
            unsafe { std::env::remove_var("LAGUN_TEST_UNHEALTHY_ONCE") };
            false
        } else {
            std::env::var_os("LAGUN_TEST_UNHEALTHY_POOL").is_none()
                && matches!(
                    tokio::time::timeout(self.config.acquire_timeout, conn.ping()).await,
                    Ok(Ok(()))
                )
        };
        #[cfg(not(feature = "test-faults"))]
        let healthy = matches!(
            tokio::time::timeout(self.config.acquire_timeout, conn.ping()).await,
            Ok(Ok(()))
        );
        if healthy {
            let mut verified = pool.verified.lock();
            let horizon = interval.saturating_mul(4);
            verified.retain(|_, verified_at| verified_at.elapsed() < horizon);
            verified.insert(id, Instant::now());
            true
        } else {
            false
        }
    }

    /// Open a one-off connection with the saved credentials, used by probes and
    /// for KILL commands when every pooled connection may be busy.
    pub async fn connect_control(&self, session_id: &str) -> Result<Conn, DatabaseConnectionError> {
        let pool = self.get_pool(session_id, None).await?;
        Conn::new(pool.control_opts.clone())
            .await
            .map_err(|error| DatabaseConnectionError {
                session_name: pool.name().to_string(),
                host: pool.host().to_string(),
                port: pool.port(),
                username: pool.username().to_string(),
                cause: error.to_string(),
            })
    }

    pub async fn kill_thread(&self, session_id: &str, thread_id: u32) -> Result<(), String> {
        let mut conn = self
            .connect_control(session_id)
            .await
            .map_err(|error| error.to_string())?;
        #[cfg(feature = "test-faults")]
        let statement = if std::env::var_os("LAGUN_TEST_BAD_KILL").is_some() {
            "KILL QUERY 999999999".to_string()
        } else {
            format!("KILL QUERY {thread_id}")
        };
        #[cfg(not(feature = "test-faults"))]
        let statement = format!("KILL QUERY {thread_id}");
        let result = conn
            .query_drop(statement)
            .await
            .map_err(|error| error.to_string());
        let _ = conn.disconnect().await;
        result
    }

    pub async fn close_pool(&self, session_id: &str) {
        let pool = self.pools.remove(session_id).map(|(_, pool)| pool);
        self.locks.remove(session_id);
        if let Some(pool) = pool {
            pool.closing.store(true, Ordering::Release);
            let _ =
                tokio::time::timeout(self.config.pool_close_grace, pool.pool.clone().disconnect())
                    .await;
            self.force_kill(&pool).await;
        }
    }

    async fn force_kill(&self, pool: &ManagedPool) {
        let ids: Vec<u32> = pool.active_ids.lock().iter().copied().collect();
        if ids.is_empty() {
            return;
        }
        let Ok(mut conn) = Conn::new(pool.control_opts.clone()).await else {
            return;
        };
        for id in ids {
            let _ = conn.query_drop(format!("KILL CONNECTION {id}")).await;
        }
        let _ = conn.disconnect().await;
        let session = pool.name();
        let connections = pool.active();
        let message = format!(
            "force-terminated database connections for {session} after the close grace period ({connections} active)"
        );
        tracing::warn!("{message}");
    }

    pub fn start_reaper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let registry = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(registry.config.pool_reap_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                registry.reap_once().await;
            }
        })
    }

    pub async fn reap_once(&self) {
        let candidates: Vec<(String, Arc<ManagedPool>)> = self
            .pools
            .iter()
            .filter(|entry| {
                !entry.value().closing()
                    && entry.value().active() == 0
                    && entry.value().idle_for() >= self.config.pool_idle
            })
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        #[cfg(feature = "test-faults")]
        if let Ok(millis) = std::env::var("LAGUN_TEST_REAP_DELAY_MS")
            && let Ok(millis) = millis.parse::<u64>()
        {
            tokio::time::sleep(Duration::from_millis(millis)).await;
        }
        for (session_id, pool) in candidates {
            if pool.closing() || pool.active() != 0 {
                continue;
            }
            let _ = self
                .pools
                .remove_if(&session_id, |_, current| Arc::ptr_eq(current, &pool));
            pool.closing.store(true, Ordering::Release);
            let _ =
                tokio::time::timeout(self.config.pool_close_grace, pool.pool.clone().disconnect())
                    .await;
            tracing::debug!(session = %pool.name(), "closed idle database pool");
        }
    }

    pub async fn close_all(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let entries: Vec<(String, Arc<ManagedPool>)> = self
            .pools
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        self.pools.clear();
        self.locks.clear();
        for (_, pool) in &entries {
            pool.closing.store(true, Ordering::Release);
        }
        for (_, pool) in &entries {
            let _ =
                tokio::time::timeout(self.config.pool_close_grace, pool.pool.clone().disconnect())
                    .await;
        }
        for (_, pool) in &entries {
            self.force_kill(pool).await;
        }
    }

    pub fn active_query_count(&self) -> usize {
        0
    }
}

#[derive(Debug)]
pub enum AcquireError {
    Capacity,
    Connection(DatabaseConnectionError),
}

impl From<DatabaseConnectionError> for AcquireError {
    fn from(value: DatabaseConnectionError) -> Self {
        Self::Connection(value)
    }
}

impl From<AcquireError> for crate::error::ApiError {
    fn from(value: AcquireError) -> Self {
        match value {
            AcquireError::Capacity => DatabaseCapacityError.into(),
            AcquireError::Connection(error) => error.into(),
        }
    }
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capacity => formatter.write_str(crate::error::CAPACITY_MESSAGE),
            Self::Connection(error) => write!(formatter, "{error}"),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::config::CryptoConfig;
    use crate::models::{SessionCreate, SessionRead};
    use std::path::PathBuf;

    fn config() -> Config {
        Config {
            db_path: PathBuf::from(":memory:"),
            sqlite_busy: Duration::from_millis(10),
            sqlite_pool_size: 1,
            audit_warning_interval: Duration::from_secs(60),
            pool_max_size: 2,
            global_connection_limit: 10,
            acquire_timeout: Duration::from_millis(20),
            pool_idle: Duration::from_secs(900),
            pool_reap_interval: Duration::from_secs(60),
            pool_close_grace: Duration::from_millis(20),
            db_healthcheck_interval: Duration::from_secs(30),
            query_max_runtime: Duration::from_secs(30),
            query_max_result_rows: 1_000_000,
            export_max_runtime: Duration::from_secs(300),
            export_max_concurrency: 3,
            export_queue_timeout: Duration::from_secs(10),
            bulk_max_statements: 3000,
            bulk_max_body_bytes: 2 * 1024 * 1024,
            bulk_max_statement_bytes: 64 * 1024,
            bulk_lock_wait_timeout: 5,
            bulk_max_runtime: Duration::from_secs(120),
            import_max_file_bytes: 1024,
            import_max_runtime: Duration::from_secs(900),
            import_max_batch_bytes: 512 * 1024,
            import_max_statement_bytes: 64 * 1024 * 1024,
            allowed_db_hosts: Vec::new(),
            ldap: None,
            log_file: None,
            dev: false,
            static_dir: None,
            crypto: CryptoConfig {
                keyring_service: "lagun-pool-test".into(),
                keyring_account: "unused".into(),
                fallback_key_path: PathBuf::from("unused"),
                disable_keyring: true,
            },
        }
    }

    async fn test_store(directory: &std::path::Path) -> Store {
        let crypto = crate::crypto::Crypto::new(CryptoConfig {
            keyring_service: "lagun-pool-test".into(),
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

    fn session_spec() -> SessionRead {
        SessionRead {
            id: "session".into(),
            name: "Saved".into(),
            host: "127.0.0.1".into(),
            port: 1,
            username: "dev".into(),
            default_db: None,
            query_limit: 100,
            ssl_enabled: false,
            selected_databases: Vec::new(),
            managed_selected_databases: Vec::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            managed: false,
            is_default: false,
        }
    }

    async fn add_session(store: &Store, host: &str, port: i64) {
        store
            .create_session(
                &SessionCreate {
                    name: "Saved".into(),
                    host: host.into(),
                    port,
                    username: "dev".into(),
                    password: "secret".into(),
                    default_db: None,
                    query_limit: 100,
                    ssl_enabled: true,
                    selected_databases: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
    }

    #[test]
    fn session_spec_and_probe_options_cover_ssl_and_empty_database() {
        let spec = SessionSpec::from_session(&session_spec(), "secret".into());
        assert_eq!(spec.default_db, None);
        assert!(!spec.ssl_enabled);
        let _ = spec.opts(&config());
        let mut tls = session_spec();
        tls.default_db = Some(String::new());
        tls.ssl_enabled = true;
        let spec = SessionSpec::from_session(&tls, "secret".into());
        assert_eq!(spec.default_db, None);
        assert!(spec.ssl_enabled);
        let _ = spec.opts(&config());
        let _ = probe_opts("localhost", 3306, "dev", "secret", false);
        let _ = probe_opts("localhost", 3306, "dev", "secret", true);
        assert!(now_millis() > 0);
    }

    #[test]
    fn acquire_errors_render_and_map_to_api_errors() {
        let capacity = AcquireError::Capacity;
        assert_eq!(capacity.to_string(), crate::error::CAPACITY_MESSAGE);
        let connection = AcquireError::Connection(DatabaseConnectionError {
            session_name: "s".into(),
            host: "h".into(),
            port: 1,
            username: "u".into(),
            cause: "c".into(),
        });
        assert!(connection.to_string().contains("Could not connect"));
        let api: crate::error::ApiError = capacity.into();
        assert_eq!(api.status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        let api: crate::error::ApiError = connection.into();
        assert_eq!(api.status, axum::http::StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn pools_are_cached_reaped_and_closed() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        add_session(&store, "127.0.0.1", 1).await;
        let session = store.list_sessions().await.unwrap()[0].id.clone();
        let registry = PoolRegistry::new(std::sync::Arc::new(config()), store.clone());

        assert!(registry.get_pool("missing", None).await.is_err());
        assert!(registry.kill_thread("missing", 1).await.is_err());
        assert!(registry.connect_control("missing").await.is_err());
        let first = registry.get_pool(&session, None).await.unwrap();
        assert_eq!(first.name(), "Saved");
        assert_eq!(first.host(), "127.0.0.1");
        assert_eq!(first.port(), 1);
        assert_eq!(first.username(), "dev");
        assert_eq!(first.active(), 0);
        let second = registry.get_pool(&session, None).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(registry.active_query_count(), 0);

        // An idle pool is reaped once the idle threshold is met.
        tokio::time::sleep(Duration::from_millis(2)).await;
        let mut zero_idle = config();
        zero_idle.pool_idle = Duration::ZERO;
        let registry_zero = PoolRegistry::new(std::sync::Arc::new(zero_idle), store.clone());
        let pool = registry_zero.get_pool(&session, None).await.unwrap();
        pool.last_used_millis
            .store(0, std::sync::atomic::Ordering::Relaxed);
        registry_zero.reap_once().await;
        assert!(registry_zero.pools.get(&session).is_none());
        // Reaping again with nothing present is a no-op.
        registry_zero.reap_once().await;

        // An active or closing pool is skipped by the reaper.
        let registry_idle = PoolRegistry::new(std::sync::Arc::new(config()), store.clone());
        let active = registry_idle.get_pool(&session, None).await.unwrap();
        active
            .last_used_millis
            .store(0, std::sync::atomic::Ordering::Relaxed);
        active.active.store(1, std::sync::atomic::Ordering::Relaxed);
        let mut zero = config();
        zero.pool_idle = Duration::ZERO;
        // Rebuild with zero idle to force the age test.
        let registry_idle = PoolRegistry::new(std::sync::Arc::new(zero), store.clone());
        let active = registry_idle.get_pool(&session, None).await.unwrap();
        active
            .last_used_millis
            .store(0, std::sync::atomic::Ordering::Relaxed);
        active.active.store(1, std::sync::atomic::Ordering::Relaxed);
        registry_idle.reap_once().await;
        assert!(registry_idle.pools.contains_key(&session));
        active.active.store(0, std::sync::atomic::Ordering::Relaxed);
        active
            .closing
            .store(true, std::sync::atomic::Ordering::Release);
        registry_idle.reap_once().await;
        assert!(registry_idle.pools.contains_key(&session));

        // close_pool removes the cached entry even when it has active ids.
        active.active_ids.lock().insert(99);
        registry_idle.close_pool(&session).await;
        assert!(registry_idle.pools.get(&session).is_none());
        registry_idle.close_pool(&session).await;

        registry.close_all().await;
        assert!(registry.pools.is_empty());
        let handle = registry.start_reaper();
        handle.abort();
    }

    #[tokio::test]
    async fn closed_stores_and_disallowed_hosts_fail_get_pool() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        add_session(&store, "outside.test", 1).await;
        let session = store.list_sessions().await.unwrap()[0].id.clone();
        let mut restricted = config();
        restricted.allowed_db_hosts = vec!["allowed.test".into()];
        let registry = PoolRegistry::new(std::sync::Arc::new(restricted), store.clone());
        let error = match registry.get_pool(&session, None).await {
            Ok(_) => panic!("disallowed host must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("not allowed"));

        store.close().await;
        let registry = PoolRegistry::new(std::sync::Arc::new(config()), store);
        assert!(registry.get_pool(&session, None).await.is_err());
    }

    #[tokio::test]
    async fn closing_cached_corrupt_and_unreachable_pools_are_handled() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        add_session(&store, "127.0.0.1", 1).await;
        let session = store.list_sessions().await.unwrap()[0].id.clone();
        let registry = PoolRegistry::new(std::sync::Arc::new(config()), store);

        let first = registry.get_pool(&session, None).await.unwrap();
        first
            .closing
            .store(true, std::sync::atomic::Ordering::Release);
        let second = registry.get_pool(&session, None).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(!second.closing());
        assert_eq!(registry.pools.len(), 1);

        // A closing cached pool is replaced before the acquire attempts a
        // checkout; the unreachable host then surfaces a connection error.
        second
            .closing
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(registry.acquire(&session, None).await.is_err());

        // Unreachable control connections surface as connection errors.
        assert!(registry.connect_control(&session).await.is_err());
        assert!(registry.kill_thread(&session, 1).await.is_err());

        // A password that cannot be decrypted fails pool creation.
        let pool = sqlx::SqlitePool::connect(&format!(
            "sqlite://{}",
            directory.path().join("lagun.db").display()
        ))
        .await
        .unwrap();
        sqlx::query("UPDATE sessions SET password_enc = 'not-a-token' WHERE id = ?")
            .bind(&session)
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        registry.pools.clear();
        assert!(registry.get_pool(&session, None).await.is_err());

        let connection = DatabaseConnectionError {
            session_name: "s".into(),
            host: "h".into(),
            port: 1,
            username: "u".into(),
            cause: "c".into(),
        };
        assert!(matches!(
            AcquireError::from(connection),
            AcquireError::Connection(_)
        ));
    }

    #[tokio::test]
    async fn acquire_without_global_capacity_returns_capacity_error() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        add_session(&store, "127.0.0.1", 1).await;
        let session = store.list_sessions().await.unwrap()[0].id.clone();
        let mut no_capacity = config();
        no_capacity.global_connection_limit = 0;
        no_capacity.acquire_timeout = Duration::from_millis(5);
        let registry = PoolRegistry::new(std::sync::Arc::new(no_capacity), store);
        let error = match registry.acquire(&session, None).await {
            Ok(_) => panic!("acquire must fail without global capacity"),
            Err(error) => error,
        };
        assert!(matches!(error, AcquireError::Capacity));
    }

    #[cfg(feature = "test-faults")]
    #[tokio::test]
    async fn reaper_skips_pools_that_become_active_during_the_sweep() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        add_session(&store, "127.0.0.1", 1).await;
        let session = store.list_sessions().await.unwrap()[0].id.clone();
        let mut zero_idle = config();
        zero_idle.pool_idle = Duration::ZERO;
        let registry = PoolRegistry::new(std::sync::Arc::new(zero_idle), store);
        let pool = registry.get_pool(&session, None).await.unwrap();
        pool.last_used_millis
            .store(0, std::sync::atomic::Ordering::Relaxed);
        unsafe { std::env::set_var("LAGUN_TEST_REAP_DELAY_MS", "200") };
        let reaper = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.reap_once().await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        pool.active.store(1, std::sync::atomic::Ordering::Relaxed);
        reaper.await.unwrap();
        unsafe { std::env::remove_var("LAGUN_TEST_REAP_DELAY_MS") };
        pool.active.store(0, std::sync::atomic::Ordering::Relaxed);
        assert!(registry.pools.contains_key(&session));
    }

    #[cfg(feature = "test-faults")]
    #[tokio::test]
    async fn reaper_skips_pools_that_close_during_the_sweep() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        add_session(&store, "127.0.0.1", 1).await;
        let session = store.list_sessions().await.unwrap()[0].id.clone();
        let mut zero_idle = config();
        zero_idle.pool_idle = Duration::ZERO;
        let registry = PoolRegistry::new(std::sync::Arc::new(zero_idle), store);
        let pool = registry.get_pool(&session, None).await.unwrap();
        pool.last_used_millis
            .store(0, std::sync::atomic::Ordering::Relaxed);
        unsafe { std::env::set_var("LAGUN_TEST_REAP_DELAY_MS", "200") };
        let reaper = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.reap_once().await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        pool.closing
            .store(true, std::sync::atomic::Ordering::Release);
        reaper.await.unwrap();
        unsafe { std::env::remove_var("LAGUN_TEST_REAP_DELAY_MS") };
        assert!(registry.pools.contains_key(&session));
    }

    #[cfg(feature = "test-faults")]
    #[tokio::test]
    async fn malformed_delay_overrides_are_ignored() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        add_session(&store, "127.0.0.1", 1).await;
        let session = store.list_sessions().await.unwrap()[0].id.clone();
        let registry = PoolRegistry::new(std::sync::Arc::new(config()), store.clone());
        unsafe { std::env::set_var("LAGUN_TEST_POOL_LOCK_DELAY_MS", "not-a-number") };
        registry.get_pool(&session, None).await.unwrap();
        unsafe { std::env::remove_var("LAGUN_TEST_POOL_LOCK_DELAY_MS") };

        let mut zero_idle = config();
        zero_idle.pool_idle = Duration::ZERO;
        zero_idle.pool_close_grace = Duration::from_millis(1);
        let registry = PoolRegistry::new(std::sync::Arc::new(zero_idle), store);
        let pool = registry.get_pool(&session, None).await.unwrap();
        pool.last_used_millis
            .store(0, std::sync::atomic::Ordering::Relaxed);
        unsafe { std::env::set_var("LAGUN_TEST_REAP_DELAY_MS", "not-a-number") };
        registry.reap_once().await;
        unsafe { std::env::remove_var("LAGUN_TEST_REAP_DELAY_MS") };
        assert!(!registry.pools.contains_key(&session));
    }

    #[tokio::test]
    async fn reaper_loop_runs_without_pools() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        let mut fast = config();
        fast.pool_reap_interval = Duration::from_millis(5);
        let registry = PoolRegistry::new(std::sync::Arc::new(fast), store);
        let handle = registry.start_reaper();
        tokio::time::sleep(Duration::from_millis(30)).await;
        handle.abort();
        let _ = handle.await;
    }
}
