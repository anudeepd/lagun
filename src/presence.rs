//! Ephemeral browser workspace presence.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{SecondsFormat, Utc};
use dashmap::DashMap;

use crate::models::{PresenceEntry, PresenceTab, PresenceUpdate};

pub const PRESENCE_TTL: Duration = Duration::from_secs(45);

#[derive(Debug, Clone)]
struct Record {
    username: String,
    client_id: String,
    active_tab_id: Option<String>,
    tabs: Vec<PresenceTab>,
    seen: Instant,
    seen_at: String,
}

#[derive(Default)]
pub struct PresenceRegistry {
    records: DashMap<(String, String), Record>,
}

impl PresenceRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn update(&self, username: &str, payload: PresenceUpdate) -> String {
        let seen_at = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false);
        let record = Record {
            username: username.to_string(),
            client_id: payload.client_id.clone(),
            active_tab_id: payload.active_tab_id,
            tabs: payload.tabs,
            seen: Instant::now(),
            seen_at: seen_at.clone(),
        };
        self.records
            .insert((username.to_string(), payload.client_id), record);
        seen_at
    }

    pub fn remove(&self, username: &str, client_id: &str) {
        self.records
            .remove(&(username.to_string(), client_id.to_string()));
    }

    pub fn reap(&self) {
        let now = Instant::now();
        self.records
            .retain(|_, record| now.duration_since(record.seen) < PRESENCE_TTL);
    }

    pub fn list(&self) -> Vec<PresenceEntry> {
        let now = Instant::now();
        self.records
            .retain(|_, record| now.duration_since(record.seen) < PRESENCE_TTL);
        self.records
            .iter()
            .map(|entry| {
                let record = entry.value();
                PresenceEntry {
                    username: record.username.clone(),
                    client_id: record.client_id.clone(),
                    active_tab_id: record.active_tab_id.clone(),
                    tabs: record
                        .tabs
                        .iter()
                        .filter_map(|tab| serde_json::to_value(tab).ok())
                        .filter_map(|value| value.as_object().cloned())
                        .collect(),
                    seen_at: record.seen_at.clone(),
                    age_seconds: (record.seen.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                }
            })
            .collect()
    }

    pub fn live_users(&self) -> usize {
        let now = Instant::now();
        self.records
            .retain(|_, record| now.duration_since(record.seen) < PRESENCE_TTL);
        let mut users: Vec<String> = self
            .records
            .iter()
            .map(|entry| entry.value().username.clone())
            .collect();
        users.sort();
        users.dedup();
        users.len()
    }

    pub fn clients_for(&self, username: &str) -> (i64, i64) {
        let now = Instant::now();
        let mut clients = 0i64;
        let mut tabs = 0i64;
        for entry in self.records.iter() {
            let record = entry.value();
            if record.username == username && now.duration_since(record.seen) < PRESENCE_TTL {
                clients += 1;
                tabs += record.tabs.len() as i64;
            }
        }
        (clients, tabs)
    }

    pub fn stale_after_seconds() -> i64 {
        PRESENCE_TTL.as_secs() as i64
    }
}

pub fn epoch_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}
