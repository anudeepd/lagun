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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn update(client: &str, active: Option<&str>, tabs: &[(&str, &str)]) -> PresenceUpdate {
        PresenceUpdate {
            client_id: client.into(),
            active_tab_id: active.map(str::to_string),
            tabs: tabs
                .iter()
                .map(|(id, kind)| PresenceTab {
                    id: (*id).into(),
                    kind: (*kind).into(),
                    label: format!("Tab {id}"),
                    session_id: "s1".into(),
                    database: Some("db".into()),
                    table: None,
                    view: None,
                    global_search: None,
                    where_filter: None,
                    row_limit: Some(10),
                })
                .collect(),
        }
    }

    #[test]
    fn updates_are_listed_grouped_and_removed() {
        let registry = PresenceRegistry::new();
        let seen = registry.update("alice", update("c1", Some("t1"), &[("t1", "query")]));
        assert!(seen.contains('T'));
        registry.update("alice", update("c2", None, &[("t2", "table")]));
        registry.update(
            "bob",
            update("c3", Some("t3"), &[("t3", "query"), ("t4", "table")]),
        );

        let entries = registry.list();
        assert_eq!(entries.len(), 3);
        let alice = entries
            .iter()
            .find(|entry| entry.client_id == "c1")
            .unwrap();
        assert_eq!(alice.username, "alice");
        assert_eq!(alice.active_tab_id.as_deref(), Some("t1"));
        assert_eq!(alice.tabs[0]["database"], "db");
        assert_eq!(alice.tabs[0]["row_limit"], 10);
        assert!(alice.age_seconds >= 0.0);

        assert_eq!(registry.live_users(), 2);
        assert_eq!(registry.clients_for("alice"), (2, 2));
        assert_eq!(registry.clients_for("carol"), (0, 0));
        registry.remove("alice", "c1");
        assert_eq!(registry.clients_for("alice"), (1, 1));
        assert_eq!(registry.list().len(), 2);
        registry.remove("missing", "missing");
    }

    #[test]
    fn expired_records_are_ignored_and_reaped() {
        let registry = PresenceRegistry::new();
        registry.update("alice", update("live", None, &[("t", "query")]));
        let stale = Record {
            username: "alice".into(),
            client_id: "stale".into(),
            active_tab_id: None,
            tabs: vec![],
            seen: Instant::now() - PRESENCE_TTL - Duration::from_secs(1),
            seen_at: "old".into(),
        };
        registry
            .records
            .insert(("alice".into(), "stale".into()), stale);
        // The stale alice record must not count as a fresh client.
        assert_eq!(registry.clients_for("alice"), (1, 1));
        assert_eq!(registry.list().len(), 1);
        assert_eq!(registry.clients_for("alice"), (1, 1));
        assert_eq!(registry.clients_for("bob"), (0, 0));
        assert_eq!(registry.live_users(), 1);

        registry.update("bob", update("other", None, &[]));
        registry.records.insert(
            ("bob".into(), "stale2".into()),
            Record {
                username: "bob".into(),
                client_id: "stale2".into(),
                active_tab_id: None,
                tabs: vec![],
                seen: Instant::now() - PRESENCE_TTL - Duration::from_secs(1),
                seen_at: "old".into(),
            },
        );
        registry.reap();
        assert_eq!(registry.list().len(), 2);
        assert_eq!(
            PresenceRegistry::stale_after_seconds(),
            PRESENCE_TTL.as_secs() as i64
        );
        assert!(epoch_seconds() > 1_600_000_000);
    }
}
