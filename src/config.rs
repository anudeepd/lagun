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
    home::home_dir()
        .filter(|path| !path.as_os_str().is_empty())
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

/// LDAP deployment metadata. With the `ldap` feature the server embeds the
/// shared LDAPGate middleware. Set `LAGUN_LDAP_PROXY_MODE` to keep the older
/// standalone-proxy header mode.
#[derive(Debug, Clone)]
pub struct LdapConfig {
    pub config_path: PathBuf,
    pub trusted_proxies: Vec<IpNet>,
    pub user_header: String,
    pub admin_users: Vec<String>,
    pub connections_config: Option<PathBuf>,
    pub proxy_mode: bool,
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
    env_raw(name).map(|value| shellexpand_home(&value))
}

/// Expand leading `~` and `~/` paths without converting the home path to UTF-8.
fn shellexpand_home(value: &str) -> PathBuf {
    if value == "~" {
        return home_dir();
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return home_dir().join(rest.trim_start_matches(std::path::is_separator));
    }
    PathBuf::from(value)
}

fn master_key_file_path() -> Result<PathBuf, ConfigError> {
    let Some(raw) = std::env::var_os("LAGUN_MASTER_KEY_FILE") else {
        return Ok(home_dir().join(".lagun/master.key"));
    };
    let value = raw
        .into_string()
        .map_err(|_| ConfigError::new("LAGUN_MASTER_KEY_FILE must be valid UTF-8"))?;
    let value = value.trim();
    if value.is_empty() {
        return Ok(home_dir().join(".lagun/master.key"));
    }
    Ok(shellexpand_home(value))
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
        return Ok(LOOPBACKS
            .iter()
            .map(|entry| entry.parse::<IpNet>().expect("valid built-in proxy CIDR"))
            .collect());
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
            .map(|value| shellexpand_home(&value))
            .unwrap_or_else(|| home_dir().join(".lagun/lagun.db"));

        let ldap = env_raw("LAGUN_LDAP_CONFIG")
            .map(|value| -> Result<LdapConfig, ConfigError> {
                let config_path = shellexpand_home(&value);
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
                    proxy_mode: env_bool("LAGUN_LDAP_PROXY_MODE"),
                })
            })
            .transpose()?;

        if ldap.is_none() && env_raw("LAGUN_CONNECTIONS_CONFIG").is_some() {
            return Err(ConfigError::new(
                "--connections-config requires --ldap-config",
            ));
        }

        let static_dir = existing_path("LAGUN_STATIC_DIR").filter(|path| path.is_dir());
        let fallback_key_path = master_key_file_path()?;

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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::ffi::OsString;

    use serial_test::serial;

    use super::*;

    const CONFIG_ENV: &[&str] = &[
        "HOME",
        "USERPROFILE",
        "LAGUN_DB",
        "LAGUN_LDAP_CONFIG",
        "LAGUN_ADMIN_USERS",
        "LAGUN_AUTH_USER_HEADER",
        "LAGUN_TRUSTED_PROXIES",
        "LAGUN_CONNECTIONS_CONFIG",
        "LAGUN_STATIC_DIR",
        "LAGUN_SQLITE_BUSY_SECONDS",
        "LAGUN_SQLITE_POOL_SIZE",
        "LAGUN_AUDIT_WRITE_WARNING_INTERVAL_SECONDS",
        "LAGUN_DB_POOL_MAX_SIZE",
        "LAGUN_DB_GLOBAL_CONNECTION_LIMIT",
        "LAGUN_DB_ACQUIRE_TIMEOUT_SECONDS",
        "LAGUN_DB_POOL_IDLE_SECONDS",
        "LAGUN_DB_POOL_REAP_INTERVAL_SECONDS",
        "LAGUN_DB_POOL_CLOSE_GRACE_SECONDS",
        "LAGUN_DB_HEALTHCHECK_SECONDS",
        "LAGUN_QUERY_MAX_RUNTIME_SECONDS",
        "LAGUN_QUERY_MAX_RESULT_ROWS",
        "LAGUN_EXPORT_MAX_RUNTIME_SECONDS",
        "LAGUN_EXPORT_MAX_CONCURRENCY",
        "LAGUN_EXPORT_QUEUE_TIMEOUT_SECONDS",
        "LAGUN_BULK_MAX_STATEMENTS",
        "LAGUN_BULK_MAX_BODY_BYTES",
        "LAGUN_BULK_MAX_STATEMENT_BYTES",
        "LAGUN_BULK_LOCK_WAIT_TIMEOUT_SECONDS",
        "LAGUN_BULK_MAX_RUNTIME_SECONDS",
        "LAGUN_IMPORT_MAX_FILE_BYTES",
        "LAGUN_IMPORT_MAX_RUNTIME_SECONDS",
        "LAGUN_IMPORT_MAX_BATCH_BYTES",
        "LAGUN_IMPORT_MAX_STATEMENT_BYTES",
        "LAGUN_ALLOWED_DB_HOSTS",
        "LAGUN_LOG_FILE",
        "LAGUN_DEV",
        "LAGUN_DISABLE_KEYRING",
        "LAGUN_MASTER_KEY_FILE",
    ];

    struct EnvGuard {
        saved: Vec<(String, Option<OsString>)>,
    }

    impl EnvGuard {
        fn capture() -> Self {
            let saved = CONFIG_ENV
                .iter()
                .map(|name| ((*name).to_string(), std::env::var_os(name)))
                .collect();
            Self { saved }
        }

        fn clear(&self) {
            for name in CONFIG_ENV {
                unsafe { std::env::remove_var(name) };
            }
        }

        fn set(&self, name: &str, value: &str) {
            unsafe { std::env::set_var(name, value) };
        }

        fn unset(&self, name: &str) {
            unsafe { std::env::remove_var(name) };
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }

    #[test]
    #[serial]
    fn environment_parsers_clamp_and_fall_back() {
        let guard = EnvGuard::capture();
        guard.clear();

        assert_eq!(env_raw("LAGUN_TEST_MISSING"), None);
        guard.set("LAGUN_TEST_MISSING", "");
        assert_eq!(env_raw("LAGUN_TEST_MISSING"), None);
        guard.set("LAGUN_TEST_MISSING", "value");
        assert_eq!(env_raw("LAGUN_TEST_MISSING").as_deref(), Some("value"));
        assert_eq!(env_string("LAGUN_TEST_MISSING", "default"), "value");
        guard.unset("LAGUN_TEST_MISSING");
        assert_eq!(env_string("LAGUN_TEST_MISSING", "default"), "default");

        assert_eq!(env_positive_int("LAGUN_TEST_INT", 7), 7);
        guard.set("LAGUN_TEST_INT", "0");
        assert_eq!(env_positive_int("LAGUN_TEST_INT", 7), 1);
        guard.set("LAGUN_TEST_INT", " 42 ");
        assert_eq!(env_positive_int("LAGUN_TEST_INT", 7), 42);
        guard.set("LAGUN_TEST_INT", "nope");
        assert_eq!(env_positive_int("LAGUN_TEST_INT", 7), 7);

        assert_eq!(env_nonnegative_f64("LAGUN_TEST_FLOAT", 1.5), 1.5);
        guard.set("LAGUN_TEST_FLOAT", "0");
        assert_eq!(env_nonnegative_f64("LAGUN_TEST_FLOAT", 1.5), 0.0);
        guard.set("LAGUN_TEST_FLOAT", "2.25");
        assert_eq!(env_nonnegative_f64("LAGUN_TEST_FLOAT", 1.5), 2.25);
        guard.set("LAGUN_TEST_FLOAT", "-1");
        assert_eq!(env_nonnegative_f64("LAGUN_TEST_FLOAT", 1.5), 1.5);
        guard.set("LAGUN_TEST_FLOAT", "NaN");
        assert_eq!(env_nonnegative_f64("LAGUN_TEST_FLOAT", 1.5), 1.5);
        guard.set("LAGUN_TEST_FLOAT", "inf");
        assert_eq!(env_nonnegative_f64("LAGUN_TEST_FLOAT", 1.5), 1.5);
        guard.set("LAGUN_TEST_FLOAT", "bad");
        assert_eq!(env_nonnegative_f64("LAGUN_TEST_FLOAT", 1.5), 1.5);

        assert_eq!(env_positive_f64("LAGUN_TEST_POSITIVE", 2.5), 2.5);
        guard.set("LAGUN_TEST_POSITIVE", "0");
        assert_eq!(env_positive_f64("LAGUN_TEST_POSITIVE", 2.5), 2.5);
        guard.set("LAGUN_TEST_POSITIVE", "-2");
        assert_eq!(env_positive_f64("LAGUN_TEST_POSITIVE", 2.5), 2.5);
        guard.set("LAGUN_TEST_POSITIVE", "3.5");
        assert_eq!(env_positive_f64("LAGUN_TEST_POSITIVE", 2.5), 3.5);
        guard.set("LAGUN_TEST_POSITIVE", "NaN");
        assert_eq!(env_positive_f64("LAGUN_TEST_POSITIVE", 2.5), 2.5);
        guard.set("LAGUN_TEST_POSITIVE", "inf");
        assert_eq!(env_positive_f64("LAGUN_TEST_POSITIVE", 2.5), 2.5);

        assert!(!env_bool("LAGUN_TEST_BOOL"));
        guard.set("LAGUN_TEST_BOOL", "0");
        assert!(env_bool("LAGUN_TEST_BOOL"));
    }

    #[test]
    #[serial]
    fn home_expansion_and_proxy_lists_handle_edges() {
        let guard = EnvGuard::capture();
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().to_string_lossy().into_owned();
        guard.clear();
        guard.set("HOME", &home);
        guard.set("USERPROFILE", &home);

        assert_eq!(home_dir(), PathBuf::from(&home));
        assert_eq!(shellexpand_home("~"), PathBuf::from(&home));
        assert_eq!(
            shellexpand_home("~/nested/file"),
            PathBuf::from(&home).join("nested").join("file")
        );
        assert_eq!(
            shellexpand_home("~//nested/file"),
            PathBuf::from(&home).join("nested").join("file")
        );
        #[cfg(unix)]
        assert_eq!(
            shellexpand_home("~/\\data.db"),
            PathBuf::from(format!("{home}/\\data.db"))
        );
        assert_eq!(shellexpand_home("~user/file"), PathBuf::from("~user/file"));
        assert_eq!(shellexpand_home("/absolute"), PathBuf::from("/absolute"));

        guard.unset("HOME");
        guard.unset("USERPROFILE");
        let os_home = home_dir();
        assert!(
            os_home.is_absolute(),
            "expected OS home, got {}",
            os_home.display()
        );
        assert_eq!(shellexpand_home("~"), os_home);
        assert_eq!(shellexpand_home("~/x"), os_home.join("x"));
        guard.set("HOME", &home);
        guard.set("USERPROFILE", &home);

        // Unset and all-empty lists fall back to loopback proxies.
        for value in [None, Some(""), Some(" , , ")] {
            match value {
                Some(value) => guard.set("LAGUN_TRUSTED_PROXIES", value),
                None => guard.unset("LAGUN_TRUSTED_PROXIES"),
            }
            let proxies = parse_trusted_proxies().unwrap();
            assert_eq!(proxies.len(), 2);
            assert_eq!(proxies[0].to_string(), "127.0.0.0/8");
            assert_eq!(proxies[1].to_string(), "::1/128");
        }

        guard.set("LAGUN_TRUSTED_PROXIES", " 127.0.0.1 , 10.0.0.0/8, ::1 ");
        let proxies = parse_trusted_proxies().unwrap();
        assert_eq!(proxies.len(), 3);
        assert_eq!(proxies[0].to_string(), "127.0.0.1/32");
        assert_eq!(proxies[1].to_string(), "10.0.0.0/8");

        guard.set("LAGUN_TRUSTED_PROXIES", "not-an-address");
        let error = parse_trusted_proxies().unwrap_err();
        assert!(error.to_string().contains("not-an-address"));
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn home_expansion_preserves_non_utf8_home_bytes() {
        use std::os::unix::ffi::OsStringExt;

        let guard = EnvGuard::capture();
        guard.clear();
        let home = OsString::from_vec(vec![b'/', b'h', b'o', 0xff]);
        unsafe { std::env::set_var("HOME", &home) };

        let config = Config::from_env().unwrap();
        assert_eq!(
            config.crypto.fallback_key_path,
            PathBuf::from(&home).join(".lagun/master.key")
        );
        assert_eq!(
            shellexpand_home("~/keys/master.key"),
            PathBuf::from(&home).join("keys/master.key")
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn non_utf8_master_key_path_is_rejected() {
        use std::os::unix::ffi::OsStringExt;

        let guard = EnvGuard::capture();
        guard.clear();
        let invalid = OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xff]);
        unsafe { std::env::set_var("LAGUN_MASTER_KEY_FILE", invalid) };

        let error = Config::from_env().unwrap_err();
        assert!(
            error.to_string().contains("LAGUN_MASTER_KEY_FILE"),
            "{error}"
        );
    }

    #[test]
    #[serial]
    fn config_without_home_uses_the_os_home_for_its_files() {
        let guard = EnvGuard::capture();
        guard.clear();
        guard.unset("HOME");
        guard.unset("USERPROFILE");

        let config = Config::from_env().unwrap();
        assert!(
            config.db_path.is_absolute(),
            "database path must not depend on the working directory: {}",
            config.db_path.display()
        );
        assert!(
            config.crypto.fallback_key_path.is_absolute(),
            "master key fallback must not depend on the working directory: {}",
            config.crypto.fallback_key_path.display()
        );
    }

    #[test]
    #[serial]
    fn config_reads_ldap_crypto_and_custom_paths() {
        let guard = EnvGuard::capture();
        guard.clear();
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let static_dir = directory.path().join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        guard.set("HOME", home.to_str().unwrap());
        guard.set("USERPROFILE", home.to_str().unwrap());

        let defaults = Config::from_env().unwrap();
        assert!(defaults.ldap.is_none());
        assert_eq!(defaults.db_path, home.join(".lagun/lagun.db"));
        assert_eq!(defaults.sqlite_busy, Duration::from_secs(10));
        assert_eq!(defaults.sqlite_pool_size, 8);
        assert_eq!(defaults.audit_warning_interval, Duration::from_secs(60));
        assert_eq!(defaults.pool_max_size, 10);
        assert_eq!(defaults.global_connection_limit, 100);
        assert_eq!(defaults.query_max_runtime, Duration::from_secs(30));
        assert_eq!(defaults.query_max_result_rows, 1_000_000);
        assert_eq!(defaults.export_max_concurrency, 3);
        assert_eq!(defaults.bulk_max_statements, 3000);
        assert_eq!(defaults.bulk_max_body_bytes, 2 * 1024 * 1024);
        assert_eq!(defaults.bulk_max_statement_bytes, 64 * 1024);
        assert_eq!(defaults.bulk_lock_wait_timeout, 5);
        assert_eq!(defaults.import_max_file_bytes, 1024 * 1024 * 1024);
        assert_eq!(defaults.import_max_batch_bytes, 512 * 1024);
        assert_eq!(defaults.import_max_statement_bytes, 64 * 1024 * 1024);
        assert!(defaults.allowed_db_hosts.is_empty());
        assert!(!defaults.dev);
        assert!(defaults.static_dir.is_none());
        assert_eq!(defaults.key_file_display(), home.join(".lagun/master.key"));
        assert_eq!(defaults.crypto.keyring_service, "lagun");
        assert_eq!(defaults.crypto.keyring_account, "master_key");
        assert!(!defaults.crypto.disable_keyring);

        guard.set("LAGUN_DB", "~/custom.db");
        guard.set("LAGUN_LDAP_CONFIG", "~/ldapgate.yaml");
        guard.set("LAGUN_ADMIN_USERS", " Bob, alice ,, bob ,, ");
        guard.set("LAGUN_AUTH_USER_HEADER", "  X-User  ");
        guard.set("LAGUN_TRUSTED_PROXIES", "10.0.0.0/8");
        guard.set("LAGUN_CONNECTIONS_CONFIG", "~/connections.yaml");
        guard.set("LAGUN_LDAP_PROXY_MODE", "1");
        guard.set("LAGUN_STATIC_DIR", static_dir.to_str().unwrap());
        guard.set("LAGUN_LOG_FILE", "~/lagun.log");
        guard.set("LAGUN_DEV", "1");
        guard.set("LAGUN_DISABLE_KEYRING", "1");
        guard.set("LAGUN_MASTER_KEY_FILE", "  ~/keys/master.key  ");
        guard.set("LAGUN_ALLOWED_DB_HOSTS", " LOCALHOST, db.internal ,,");
        guard.set("LAGUN_AUDIT_WRITE_WARNING_INTERVAL_SECONDS", "-4");
        guard.set("LAGUN_SQLITE_BUSY_SECONDS", "2.5");
        guard.set("LAGUN_SQLITE_POOL_SIZE", "0");
        guard.set("LAGUN_BULK_MAX_BODY_BYTES", "999999999999");
        guard.set("LAGUN_IMPORT_MAX_FILE_BYTES", "-5");
        guard.set("LAGUN_QUERY_MAX_RESULT_ROWS", "oops");
        guard.set("LAGUN_DB_HEALTHCHECK_SECONDS", "0");

        let config = Config::from_env().unwrap();
        assert_eq!(config.db_path, home.join("custom.db"));
        assert_eq!(config.sqlite_busy, Duration::from_secs_f64(2.5));
        assert_eq!(config.sqlite_pool_size, 1);
        assert_eq!(config.audit_warning_interval, Duration::ZERO);
        assert_eq!(config.query_max_result_rows, 1_000_000);
        assert_eq!(config.db_healthcheck_interval, Duration::ZERO);
        assert_eq!(config.bulk_max_body_bytes, 512 * 1024 * 1024);
        assert_eq!(config.import_max_file_bytes, 1);
        assert_eq!(
            config.allowed_db_hosts,
            vec!["localhost".to_string(), "db.internal".to_string()]
        );
        assert_eq!(config.static_dir.as_deref(), Some(static_dir.as_path()));
        assert_eq!(config.log_file, Some(home.join("lagun.log")));
        assert!(config.dev);
        assert!(config.crypto.disable_keyring);
        assert_eq!(config.key_file_display(), home.join("keys/master.key"));
        assert_eq!(
            config.crypto.fallback_key_path,
            home.join("keys/master.key")
        );

        // A whitespace-only master key path falls back to the default location.
        guard.set("LAGUN_MASTER_KEY_FILE", "   ");
        let fallback_key = Config::from_env().unwrap();
        assert_eq!(
            fallback_key.key_file_display(),
            home.join(".lagun/master.key")
        );
        assert_eq!(
            fallback_key.crypto.fallback_key_path,
            home.join(".lagun/master.key")
        );

        let ldap = config.ldap.expect("ldap config");
        assert_eq!(ldap.config_path, home.join("ldapgate.yaml"));
        assert_eq!(ldap.user_header, "x-user");
        assert_eq!(
            ldap.admin_users,
            vec!["alice".to_string(), "bob".to_string()]
        );
        assert_eq!(ldap.trusted_proxies.len(), 1);
        assert_eq!(ldap.connections_config, Some(home.join("connections.yaml")));
        assert!(ldap.proxy_mode);

        // A static path that is a file is ignored.
        let file = directory.path().join("static.txt");
        std::fs::write(&file, "x").unwrap();
        guard.set("LAGUN_STATIC_DIR", file.to_str().unwrap());
        assert!(Config::from_env().unwrap().static_dir.is_none());

        // A whitespace-only identity header is invalid.
        guard.set("LAGUN_AUTH_USER_HEADER", "   ");
        let error = Config::from_env().unwrap_err();
        assert!(error.to_string().contains("LAGUN_AUTH_USER_HEADER"));

        guard.set("LAGUN_AUTH_USER_HEADER", "X-User");
        guard.set("LAGUN_TRUSTED_PROXIES", "bad");
        assert!(Config::from_env().is_err());

        guard.unset("LAGUN_TRUSTED_PROXIES");
        guard.unset("LAGUN_LDAP_CONFIG");
        guard.set("LAGUN_CONNECTIONS_CONFIG", "connections.yaml");
        let error = Config::from_env().unwrap_err();
        assert!(error.to_string().contains("--ldap-config"));
    }
}
