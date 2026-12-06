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
