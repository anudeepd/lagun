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
        if let Some(conn) = self.conn.take() {
            let _ = conn.disconnect().await;
        }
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
        let result = tokio::time::timeout(self.config.acquire_timeout, conn.ping()).await;
        if matches!(result, Ok(Ok(()))) {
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
        tracing::warn!(
            session = %pool.name(),
            connections = %pool.active(),
            "force-terminated database connections after the close grace period"
        );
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
