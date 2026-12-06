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
