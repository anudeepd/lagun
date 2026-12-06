//! Process configuration, parsed once at startup from the environment.
//!
//! Every knob has the same name, default, and clamping behaviour as the Python
//! server this binary replaces. Parsing happens at the process boundary
//! (`Config::from_env`), so the rest of the code trusts plain typed fields.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ipnet::IpNet;
use tracing::warn;

use crate::error::ConfigError;

fn env_raw(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn env_string(name: &str, default: &str) -> String {
    env_raw(name).unwrap_or_else(|| default.to_string())
}

fn env_positive_int(name: &str, default: i64) -> i64 {
    match env_raw(name).map(|value| value.trim().parse::<i64>()) {
        Some(Ok(value)) => value.max(1),
        Some(Err(_)) => {
            warn!(variable = name, "invalid integer; using the default");
            default
        }
        None => default,
    }
}

fn env_nonnegative_f64(name: &str, default: f64) -> f64 {
    match env_raw(name).map(|value| value.trim().parse::<f64>()) {
        Some(Ok(value)) if value.is_finite() && value >= 0.0 => value,
        Some(_) => {
            warn!(variable = name, "invalid number; using the default");
            default
        }
        None => default,
    }
}

fn env_positive_f64(name: &str, default: f64) -> f64 {
    match env_raw(name).map(|value| value.trim().parse::<f64>()) {
        Some(Ok(value)) if value.is_finite() && value > 0.0 => value,
        Some(_) => {
            warn!(variable = name, "invalid number; using the default");
            default
        }
        None => default,
    }
}

fn env_bool(name: &str) -> bool {
    env_raw(name).is_some()
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Credential-encryption settings shared by the store and the config importer.
#[derive(Debug, Clone)]
pub struct CryptoConfig {
    pub keyring_service: String,
    pub keyring_account: String,
    pub fallback_key_path: PathBuf,
    pub disable_keyring: bool,
}

/// LDAP deployment metadata. Authentication itself is done by LDAPGate in
/// standalone proxy mode; this process only consumes the identity header it
/// injects and, for administrators, edits the shared YAML allowlist.
#[derive(Debug, Clone)]
pub struct LdapConfig {
    pub config_path: PathBuf,
    pub trusted_proxies: Vec<IpNet>,
    pub user_header: String,
    pub admin_users: Vec<String>,
    pub connections_config: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub db_path: PathBuf,
    pub sqlite_busy: Duration,
    pub sqlite_pool_size: u32,
    pub audit_warning_interval: Duration,

    pub pool_max_size: usize,
    pub global_connection_limit: usize,
    pub acquire_timeout: Duration,
    pub pool_idle: Duration,
    pub pool_reap_interval: Duration,
    pub pool_close_grace: Duration,
    pub db_healthcheck_interval: Duration,

    pub query_max_runtime: Duration,
    pub query_max_result_rows: u64,

    pub export_max_runtime: Duration,
    pub export_max_concurrency: usize,
    pub export_queue_timeout: Duration,

    pub bulk_max_statements: usize,
    pub bulk_max_body_bytes: usize,
    pub bulk_max_statement_bytes: usize,
    pub bulk_lock_wait_timeout: u32,
    pub bulk_max_runtime: Duration,

    pub import_max_file_bytes: u64,
    pub import_max_runtime: Duration,
    pub import_max_batch_bytes: usize,
    pub import_max_statement_bytes: usize,

    pub allowed_db_hosts: Vec<String>,
    pub ldap: Option<LdapConfig>,
    pub log_file: Option<PathBuf>,
    pub dev: bool,
    pub static_dir: Option<PathBuf>,
    pub crypto: CryptoConfig,
}

fn existing_path(name: &str) -> Option<PathBuf> {
    env_raw(name).map(|value| PathBuf::from(shellexpand_home(&value)))
}

/// Expand a leading `~` the way the Python CLI did with `Path.expanduser()`.
fn shellexpand_home(value: &str) -> String {
    if value == "~" {
        return home_dir().to_string_lossy().into_owned();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return home_dir().join(rest).to_string_lossy().into_owned();
    }
    value.to_string()
}

const LOOPBACKS: &[&str] = &["127.0.0.0/8", "::1/128"];

fn parse_trusted_proxies() -> Result<Vec<IpNet>, ConfigError> {
    let raw = env_raw("LAGUN_TRUSTED_PROXIES");
    let entries: Vec<String> = raw
        .as_deref()
        .map(|value| {
            value
                .split(',')
                .map(|part| part.trim().to_string())
                .collect()
        })
        .unwrap_or_default();
    if entries.iter().all(String::is_empty) {
        return LOOPBACKS
            .iter()
            .map(|entry| {
                entry.parse::<IpNet>().map_err(|error| {
                    ConfigError::new(format!("invalid built-in proxy CIDR: {error}"))
                })
            })
            .collect();
    }
    entries
        .into_iter()
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            if let Ok(net) = entry.parse::<IpNet>() {
                return Ok(net);
            }
            if let Ok(ip) = entry.parse::<IpAddr>() {
                return Ok(IpNet::from(ip));
            }
            Err(ConfigError::new(format!(
                "LAGUN_TRUSTED_PROXIES entry {entry:?} is not an IP address or CIDR"
            )))
        })
        .collect()
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let db_path = env_raw("LAGUN_DB")
            .map(|value| PathBuf::from(shellexpand_home(&value)))
            .unwrap_or_else(|| home_dir().join(".lagun/lagun.db"));

        let ldap = env_raw("LAGUN_LDAP_CONFIG")
            .map(|value| -> Result<LdapConfig, ConfigError> {
                let config_path = PathBuf::from(shellexpand_home(&value));
                let admin_users = env_raw("LAGUN_ADMIN_USERS")
                    .map(|raw| {
                        let mut users: Vec<String> = raw
                            .split(',')
                            .map(|user| user.trim().to_lowercase())
                            .filter(|user| !user.is_empty())
                            .collect();
                        users.sort();
                        users.dedup();
                        users
                    })
                    .unwrap_or_default();
                let user_header = env_string("LAGUN_AUTH_USER_HEADER", "X-Forwarded-User")
                    .trim()
                    .to_string();
                if user_header.is_empty() {
                    return Err(ConfigError::new("LAGUN_AUTH_USER_HEADER must not be empty"));
                }
                Ok(LdapConfig {
                    config_path,
                    trusted_proxies: parse_trusted_proxies()?,
                    user_header: user_header.to_ascii_lowercase(),
                    admin_users,
                    connections_config: existing_path("LAGUN_CONNECTIONS_CONFIG"),
                })
            })
            .transpose()?;

        if ldap.is_none() && env_raw("LAGUN_CONNECTIONS_CONFIG").is_some() {
            return Err(ConfigError::new(
                "--connections-config requires --ldap-config",
            ));
        }

        let static_dir = existing_path("LAGUN_STATIC_DIR").filter(|path| path.is_dir());
        let fallback_key_path = home_dir().join(".lagun/master.key");

        let config = Self {
            db_path,
            sqlite_busy: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_SQLITE_BUSY_SECONDS",
                10.0,
            )),
            sqlite_pool_size: env_positive_int("LAGUN_SQLITE_POOL_SIZE", 8).min(64) as u32,
            audit_warning_interval: Duration::from_secs_f64(
                env_raw("LAGUN_AUDIT_WRITE_WARNING_INTERVAL_SECONDS")
                    .and_then(|value| value.trim().parse::<f64>().ok())
                    .map(|value| value.max(0.0))
                    .unwrap_or(60.0),
            ),
            pool_max_size: env_positive_int("LAGUN_DB_POOL_MAX_SIZE", 10).min(1000) as usize,
            global_connection_limit: env_positive_int("LAGUN_DB_GLOBAL_CONNECTION_LIMIT", 100)
                .min(100_000) as usize,
            acquire_timeout: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_DB_ACQUIRE_TIMEOUT_SECONDS",
                10.0,
            )),
            pool_idle: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_DB_POOL_IDLE_SECONDS",
                900.0,
            )),
            pool_reap_interval: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_DB_POOL_REAP_INTERVAL_SECONDS",
                60.0,
            )),
            pool_close_grace: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_DB_POOL_CLOSE_GRACE_SECONDS",
                5.0,
            )),
            db_healthcheck_interval: Duration::from_secs_f64(env_nonnegative_f64(
                "LAGUN_DB_HEALTHCHECK_SECONDS",
                30.0,
            )),
            query_max_runtime: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_QUERY_MAX_RUNTIME_SECONDS",
                30.0,
            )),
            query_max_result_rows: env_positive_int("LAGUN_QUERY_MAX_RESULT_ROWS", 1_000_000)
                as u64,
            export_max_runtime: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_EXPORT_MAX_RUNTIME_SECONDS",
                300.0,
            )),
            export_max_concurrency: env_positive_int("LAGUN_EXPORT_MAX_CONCURRENCY", 3).min(1024)
                as usize,
            export_queue_timeout: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_EXPORT_QUEUE_TIMEOUT_SECONDS",
                10.0,
            )),
            bulk_max_statements: env_positive_int("LAGUN_BULK_MAX_STATEMENTS", 3000).min(1_000_000)
                as usize,
            bulk_max_body_bytes: env_positive_int("LAGUN_BULK_MAX_BODY_BYTES", 2 * 1024 * 1024)
                .min(512 * 1024 * 1024) as usize,
            bulk_max_statement_bytes: env_positive_int("LAGUN_BULK_MAX_STATEMENT_BYTES", 64 * 1024)
                .min(64 * 1024 * 1024) as usize,
            bulk_lock_wait_timeout: env_positive_int("LAGUN_BULK_LOCK_WAIT_TIMEOUT_SECONDS", 5)
                .min(3600) as u32,
            bulk_max_runtime: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_BULK_MAX_RUNTIME_SECONDS",
                120.0,
            )),
            import_max_file_bytes: env_positive_int(
                "LAGUN_IMPORT_MAX_FILE_BYTES",
                1024 * 1024 * 1024,
            ) as u64,
            import_max_runtime: Duration::from_secs_f64(env_positive_f64(
                "LAGUN_IMPORT_MAX_RUNTIME_SECONDS",
                900.0,
            )),
            import_max_batch_bytes: env_positive_int("LAGUN_IMPORT_MAX_BATCH_BYTES", 512 * 1024)
                .min(64 * 1024 * 1024) as usize,
            import_max_statement_bytes: env_positive_int(
                "LAGUN_IMPORT_MAX_STATEMENT_BYTES",
                64 * 1024 * 1024,
            )
            .min(1024 * 1024 * 1024) as usize,
            allowed_db_hosts: env_raw("LAGUN_ALLOWED_DB_HOSTS")
                .map(|raw| {
                    raw.split(',')
                        .map(|entry| entry.trim().to_lowercase())
                        .filter(|entry| !entry.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            ldap,
            log_file: existing_path("LAGUN_LOG_FILE"),
            dev: env_bool("LAGUN_DEV"),
            static_dir,
            crypto: CryptoConfig {
                keyring_service: "lagun".to_string(),
                keyring_account: "master_key".to_string(),
                fallback_key_path,
                disable_keyring: env_bool("LAGUN_DISABLE_KEYRING"),
            },
        };
        Ok(config)
    }

    pub fn key_file_display(&self) -> &Path {
        &self.crypto.fallback_key_path
    }
}
