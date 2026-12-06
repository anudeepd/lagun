//! Outbound database-host allowlist.

use std::net::IpAddr;

use ipnet::IpNet;

use crate::config::Config;
use crate::error::HostNotAllowedError;

pub fn host_allowed(config: &Config, host: &str) -> bool {
    if config.allowed_db_hosts.is_empty() {
        return true;
    }
    let candidate = host.trim().to_lowercase();
    if candidate.is_empty() {
        return false;
    }
    if config
        .allowed_db_hosts
        .iter()
        .any(|entry| entry == &candidate)
    {
        return true;
    }
    if config
        .allowed_db_hosts
        .iter()
        .any(|entry| entry.starts_with("*.") && candidate.ends_with(&entry[1..]))
    {
        return true;
    }
    let Ok(address) = candidate.parse::<IpAddr>() else {
        return false;
    };
    config.allowed_db_hosts.iter().any(|entry| {
        entry
            .parse::<IpNet>()
            .map(|network| network.contains(&address))
            .unwrap_or(false)
    })
}

pub fn require_host_allowed(config: &Config, host: &str) -> Result<(), HostNotAllowedError> {
    if host_allowed(config, host) {
        Ok(())
    } else {
        Err(HostNotAllowedError)
    }
}

pub fn filter_system_databases(databases: impl IntoIterator<Item = String>) -> Vec<String> {
    databases
        .into_iter()
        .filter(|name| {
            !crate::db::util::SYSTEM_DBS
                .iter()
                .any(|system| system.eq_ignore_ascii_case(name))
        })
        .collect()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::config::CryptoConfig;
    use std::path::PathBuf;
    use std::time::Duration;

    fn config_with(hosts: &[&str]) -> Config {
        Config {
            db_path: PathBuf::from(":memory:"),
            sqlite_busy: Duration::from_secs(1),
            sqlite_pool_size: 8,
            audit_warning_interval: Duration::from_secs(60),
            pool_max_size: 10,
            global_connection_limit: 100,
            acquire_timeout: Duration::from_secs(10),
            pool_idle: Duration::from_secs(900),
            pool_reap_interval: Duration::from_secs(60),
            pool_close_grace: Duration::from_secs(5),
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
            import_max_file_bytes: 1024 * 1024,
            import_max_runtime: Duration::from_secs(900),
            import_max_batch_bytes: 512 * 1024,
            import_max_statement_bytes: 64 * 1024 * 1024,
            allowed_db_hosts: hosts.iter().map(|host| host.to_string()).collect(),
            ldap: None,
            log_file: None,
            dev: false,
            static_dir: None,
            crypto: CryptoConfig {
                keyring_service: "lagun".into(),
                keyring_account: "master_key".into(),
                fallback_key_path: PathBuf::from("/tmp/key"),
                disable_keyring: true,
            },
        }
    }

    #[test]
    fn exact_wildcard_and_cidr_rules() {
        let config = config_with(&["db.internal", "*.example.com", "10.0.0.0/8"]);
        assert!(host_allowed(&config, "DB.internal"));
        assert!(host_allowed(&config, "a.example.com"));
        assert!(!host_allowed(&config, "example.com"));
        assert!(host_allowed(&config, "10.2.3.4"));
        assert!(!host_allowed(&config, "11.2.3.4"));
        assert!(!host_allowed(&config, ""));
        assert!(!host_allowed(&config, "not-an-ip"));
        assert!(require_host_allowed(&config, "db.internal").is_ok());
        assert!(require_host_allowed(&config, "outside.test").is_err());
        let open = config_with(&[]);
        assert!(host_allowed(&open, "anything.test"));
    }

    #[test]
    fn system_databases_are_filtered_case_insensitively() {
        let databases = vec![
            "app".to_string(),
            "information_schema".to_string(),
            "MYSQL".to_string(),
            "sys".to_string(),
            "performance_schema".to_string(),
        ];
        assert_eq!(filter_system_databases(databases), vec!["app".to_string()]);
    }
}
