//! Bounded, asynchronous audit writer.
//!
//! Auditing must never fail or slow the request it describes. The middleware
//! hands records to a bounded queue; a single writer serializes SQLite writes.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::config::Config;
use crate::store::Store;

#[derive(Debug)]
pub struct AuditRecord {
    pub username: String,
    pub method: String,
    pub path: String,
    pub session_id: Option<String>,
    pub details: Option<String>,
    pub status_code: i64,
    pub duration_ms: f64,
}

pub struct AuditSink {
    sender: Mutex<Option<mpsc::Sender<AuditRecord>>>,
    dropped: AtomicU64,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AuditSink {
    pub fn start(store: Store, config: Arc<Config>) -> Arc<Self> {
        let (sender, mut receiver) = mpsc::channel::<AuditRecord>(8192);
        let warning_interval = config.audit_warning_interval;
        let task = tokio::spawn(async move {
            let mut last_warning: Option<Instant> = None;
            let mut suppressed = 0u64;
            while let Some(record) = receiver.recv().await {
                let result = store
                    .record_audit(
                        &record.username,
                        &record.method,
                        &record.path,
                        record.session_id.as_deref(),
                        record.details.as_deref(),
                        record.status_code,
                        record.duration_ms,
                    )
                    .await;
                if let Err(error) = result {
                    let now = Instant::now();
                    let due = last_warning.is_none_or(|last| {
                        warning_interval.is_zero() || now.duration_since(last) >= warning_interval
                    });
                    if due {
                        let held = if suppressed > 0 {
                            format!(" ({suppressed} earlier failures suppressed)")
                        } else {
                            String::new()
                        };
                        tracing::warn!(%error, "could not write audit event{held}");
                        last_warning = Some(now);
                        suppressed = 0;
                    } else {
                        suppressed += 1;
                    }
                }
            }
        });
        Arc::new(Self {
            sender: Mutex::new(Some(sender)),
            dropped: AtomicU64::new(0),
            task: Mutex::new(Some(task)),
        })
    }

    pub fn record(&self, record: AuditRecord) {
        let sender = self.sender.lock().clone();
        let Some(sender) = sender else {
            return;
        };
        if let Err(error) = sender.try_send(record) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            if self.dropped.load(Ordering::Relaxed) % 1000 == 1 {
                tracing::warn!(%error, "audit queue full; dropped audit events");
            }
        }
    }

    pub async fn shutdown(&self) {
        let sender = self.sender.lock().take();
        drop(sender);
        let task = self.task.lock().take();
        if let Some(task) = task {
            let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    async fn test_store(directory: &std::path::Path) -> Store {
        let crypto = crate::crypto::Crypto::new(crate::config::CryptoConfig {
            keyring_service: "lagun-audit-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: directory.join("master.key"),
            disable_keyring: true,
        });
        Store::open(
            &directory.join("lagun.db"),
            crypto,
            // Store::open adds one second to this for pool acquisition.
            // Leave room for SQLite setup on busy CI runners.
            Duration::from_secs(30),
            1,
        )
        .await
        .expect("open audit test store")
    }

    fn record(username: &str) -> AuditRecord {
        AuditRecord {
            username: username.into(),
            method: "POST".into(),
            path: "/api/v1/test".into(),
            session_id: Some("s1".into()),
            details: Some("{\"ok\":true}".into()),
            status_code: 200,
            duration_ms: 1.25,
        }
    }

    #[tokio::test]
    async fn records_events_and_stops_accepting_after_shutdown() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        let config = std::sync::Arc::new(test_config(directory.path()));
        let sink = AuditSink::start(store.clone(), config);
        sink.record(record("alice"));
        sink.shutdown().await;
        let events = store
            .list_audit(None, None, 10, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].username, "alice");
        // Recording after shutdown is a no-op.
        sink.record(record("bob"));
        sink.shutdown().await;
        assert_eq!(
            store
                .list_audit(None, None, 10, None, None, None, None)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn suppressed_failures_are_reported_after_the_warning_interval() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        store.close().await;
        let mut config = test_config(directory.path());
        config.audit_warning_interval = Duration::from_millis(5);
        let sink = AuditSink::start(store, std::sync::Arc::new(config));
        sink.record(record("first"));
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.record(record("second"));
        sink.record(record("third"));
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.record(record("fourth"));
        sink.shutdown().await;
    }

    #[tokio::test]
    async fn failed_writes_and_full_queues_are_tolerated() {
        let directory = tempfile::tempdir().unwrap();
        let store = test_store(directory.path()).await;
        store.close().await;
        let config = std::sync::Arc::new(test_config(directory.path()));
        let sink = AuditSink::start(store, config);
        for index in 0..4 {
            sink.record(record(&format!("user{index}")));
        }
        sink.shutdown().await;

        // A positive warning interval suppresses repeated failures.
        let store = test_store(directory.path()).await;
        store.close().await;
        let mut throttled = test_config(directory.path());
        throttled.audit_warning_interval = Duration::from_secs(3600);
        let sink = AuditSink::start(store, std::sync::Arc::new(throttled));
        sink.record(record("first"));
        sink.record(record("second"));
        sink.record(record("third"));
        sink.shutdown().await;

        // A tiny channel with a live receiver drops records instead of blocking.
        let (sender, _receiver) = mpsc::channel(1);
        let sink = AuditSink {
            sender: Mutex::new(Some(sender)),
            dropped: AtomicU64::new(1000),
            task: Mutex::new(None),
        };
        sink.record(record("first"));
        sink.record(record("second"));
        assert_eq!(sink.dropped.load(Ordering::Relaxed), 1001);
        sink.shutdown().await;

        // The warning is throttled to the first drop of each thousand.
        let (sender, _receiver) = mpsc::channel(1);
        let sink = AuditSink {
            sender: Mutex::new(Some(sender)),
            dropped: AtomicU64::new(0),
            task: Mutex::new(None),
        };
        sink.record(record("first"));
        sink.record(record("second"));
        sink.record(record("third"));
        assert_eq!(sink.dropped.load(Ordering::Relaxed), 2);
        sink.shutdown().await;
    }

    fn test_config(directory: &std::path::Path) -> Config {
        let _ = directory;
        Config {
            db_path: PathBuf::from("unused"),
            sqlite_busy: Duration::from_millis(10),
            sqlite_pool_size: 1,
            audit_warning_interval: Duration::ZERO,
            pool_max_size: 1,
            global_connection_limit: 1,
            acquire_timeout: Duration::from_secs(1),
            pool_idle: Duration::from_secs(1),
            pool_reap_interval: Duration::from_secs(1),
            pool_close_grace: Duration::from_secs(1),
            db_healthcheck_interval: Duration::from_secs(1),
            query_max_runtime: Duration::from_secs(1),
            query_max_result_rows: 100,
            export_max_runtime: Duration::from_secs(1),
            export_max_concurrency: 1,
            export_queue_timeout: Duration::from_secs(1),
            bulk_max_statements: 10,
            bulk_max_body_bytes: 1024,
            bulk_max_statement_bytes: 1024,
            bulk_lock_wait_timeout: 1,
            bulk_max_runtime: Duration::from_secs(1),
            import_max_file_bytes: 1024,
            import_max_runtime: Duration::from_secs(1),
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
                fallback_key_path: directory.join("unused.key"),
                disable_keyring: true,
            },
        }
    }
}
