//! Authentication boundary and LDAPGate policy-file mutation.
//!
//! LDAPGate runs in standalone reverse-proxy mode and injects a username
//! header. This process accepts that header only from a configured trusted
//! proxy, so exposing Lagun directly cannot be used to forge an identity.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::RwLock;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::LdapConfig;
use crate::error::ApiError;

#[derive(Debug, Clone, Default)]
pub struct Identity {
    pub username: Option<String>,
    pub admin: bool,
}

impl Identity {
    pub fn local() -> Self {
        Self::default()
    }

    #[cfg(feature = "ldap")]
    pub fn from_auth_user(user: &ldapgate::AuthUser, admin: bool) -> Self {
        Self {
            username: Some(user.username.clone()),
            admin,
        }
    }

    pub fn require_username(&self) -> Result<&str, ApiError> {
        self.username
            .as_deref()
            .ok_or_else(|| ApiError::unauthorized("Authentication required"))
    }

    pub fn require_admin(&self, ldap_enabled: bool) -> Result<&str, ApiError> {
        if !ldap_enabled {
            return Err(ApiError::forbidden(
                "Admin console requires LDAP authentication and LAGUN_ADMIN_USERS.",
            ));
        }
        match self.username.as_deref() {
            Some(username) if self.admin => Ok(username),
            _ => Err(ApiError::forbidden("Administrator access denied")),
        }
    }
}

#[derive(Debug, Deserialize)]
struct LdapDocument {
    #[serde(default)]
    ldap: Option<LdapSection>,
    #[serde(default)]
    proxy: Option<ProxySection>,
}

#[derive(Debug, Deserialize)]
struct LdapSection {
    #[serde(default)]
    allowed_users: Option<Vec<serde_norway::Value>>,
}

#[derive(Debug, Deserialize)]
struct ProxySection {
    #[serde(default)]
    idle_timeout: i64,
}

pub struct LdapRuntime {
    pub config: LdapConfig,
    pub policy: LdapPolicyStore,
    pub idle_timeout: i64,
    allowed_users: RwLock<Vec<String>>,
    fingerprint: RwLock<String>,
}

impl LdapRuntime {
    pub fn load(config: LdapConfig) -> Result<Arc<Self>, String> {
        let policy = LdapPolicyStore::new(Some(config.config_path.clone()));
        let (document, fingerprint) = policy.read_document()?;
        let allowed = document
            .ldap
            .as_ref()
            .and_then(|ldap| ldap.allowed_users.as_ref())
            .map(|users| {
                users
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let idle_timeout = std::env::var("LAGUN_LDAP_IDLE_TIMEOUT")
            .ok()
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|value| *value >= 0)
            .unwrap_or_else(|| {
                document
                    .proxy
                    .as_ref()
                    .map(|proxy| proxy.idle_timeout.max(0))
                    .unwrap_or(0)
            });
        Ok(Arc::new(Self {
            config,
            policy,
            idle_timeout,
            allowed_users: RwLock::new(allowed),
            fingerprint: RwLock::new(fingerprint),
        }))
    }

    pub fn authenticate(
        &self,
        headers: &axum::http::HeaderMap,
        peer: IpAddr,
    ) -> Result<Identity, ApiError> {
        if !self
            .config
            .trusted_proxies
            .iter()
            .any(|network| network.contains(&peer))
        {
            return Err(ApiError::forbidden(
                "Requests must come through the configured LDAP proxy",
            ));
        }
        let header = headers
            .get(&self.config.user_header)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .unwrap_or_default();
        if header.is_empty() {
            return Err(ApiError::unauthorized("Authentication required"));
        }
        if header.len() > 256 {
            return Err(ApiError::unauthorized("Authentication required"));
        }
        let username = header.to_string();
        let admin = self
            .config
            .admin_users
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&username));
        Ok(Identity {
            username: Some(username),
            admin,
        })
    }

    pub fn allowed_users(&self) -> Vec<String> {
        self.allowed_users.read().clone()
    }

    pub fn fingerprint(&self) -> String {
        self.fingerprint.read().clone()
    }

    pub fn apply_mutation(&self, allowed: Vec<String>, fingerprint: String) {
        *self.allowed_users.write() = allowed;
        *self.fingerprint.write() = fingerprint;
    }
}

#[derive(Clone)]
pub struct LdapPolicyStore {
    path: Option<PathBuf>,
}

#[derive(Debug)]
pub struct PolicySnapshot {
    pub fingerprint: String,
    pub allowed_users: Vec<String>,
}

#[derive(Debug)]
pub struct PolicyMutation {
    pub fingerprint: String,
    pub backup_id: String,
    pub allowed_users: Vec<String>,
}

#[derive(Debug)]
pub enum PolicyError {
    Unavailable(String),
    Conflict(String),
    Invalid(String),
}

impl PolicyError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable(message) | Self::Conflict(message) | Self::Invalid(message) => {
                message
            }
        }
    }
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for PolicyError {}

#[cfg(test)]
thread_local! {
    static POLICY_FAILURE: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn set_injected_failure(step: Option<&'static str>) {
    POLICY_FAILURE.with(|value| value.set(step));
}

#[cfg(test)]
fn injected_failure(step: &str) -> bool {
    POLICY_FAILURE.with(|value| value.get() == Some(step))
}

#[cfg(not(test))]
fn injected_failure(_step: &str) -> bool {
    false
}

impl LdapPolicyStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    pub fn path(&self) -> Result<&Path, PolicyError> {
        self.path.as_deref().ok_or_else(|| {
            PolicyError::Unavailable("LDAP configuration path is not configured".into())
        })
    }

    fn read_raw(&self) -> Result<(Vec<u8>, String), PolicyError> {
        let path = self.path()?;
        if path.is_symlink() {
            return Err(PolicyError::Unavailable(
                "LDAP configuration symlinks are not supported".into(),
            ));
        }
        let raw = std::fs::read(path)
            .map_err(|_| PolicyError::Unavailable("LDAP configuration cannot be read".into()))?;
        let fingerprint = hex::encode(Sha256::digest(&raw));
        Ok((raw, fingerprint))
    }

    fn read_document(&self) -> Result<(LdapDocument, String), String> {
        let (raw, fingerprint) = self
            .read_raw()
            .map_err(|error| error.message().to_string())?;
        let document: LdapDocument = serde_norway::from_slice(&raw)
            .map_err(|_| "LDAP configuration is not valid YAML".to_string())?;
        if document.ldap.is_none() {
            return Err("LDAP configuration must contain a mapping at ldap".to_string());
        }
        Ok((document, fingerprint))
    }

    pub fn snapshot(&self) -> Result<PolicySnapshot, PolicyError> {
        let (raw, fingerprint) = self.read_raw()?;
        let document: serde_norway::Value = serde_norway::from_slice(&raw)
            .map_err(|_| PolicyError::Invalid("LDAP configuration is not valid YAML".into()))?;
        let allowed = allowed_list(&document)?;
        Ok(PolicySnapshot {
            fingerprint,
            allowed_users: allowed,
        })
    }

    pub fn mutate(
        &self,
        username: &str,
        enabled: bool,
        expected_fingerprint: Option<&str>,
    ) -> Result<PolicyMutation, PolicyError> {
        self.mutate_with(username, enabled, expected_fingerprint, |_| Ok(()))
    }

    pub fn mutate_with<F>(
        &self,
        username: &str,
        enabled: bool,
        expected_fingerprint: Option<&str>,
        apply: F,
    ) -> Result<PolicyMutation, PolicyError>
    where
        F: FnOnce(&[String]) -> Result<(), PolicyError>,
    {
        let path = self.path()?.to_path_buf();
        if path.is_symlink() {
            return Err(PolicyError::Unavailable(
                "LDAP configuration symlinks are not supported".into(),
            ));
        }
        let lock_path = path.with_file_name(format!(
            ".{}.lock",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("ldapgate.yaml")
        ));
        let lock_file = open_private_policy_file(&lock_path, false).map_err(|_| {
            PolicyError::Unavailable("LDAP configuration lock is unavailable".into())
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
        }
        if injected_failure("lock") {
            return Err(PolicyError::Unavailable(
                "LDAP configuration lock is unavailable".into(),
            ));
        }
        lock_policy_file(&lock_file)?;

        let result = self.mutate_locked(&path, username, enabled, expected_fingerprint, apply);
        let _ = fs2::FileExt::unlock(&lock_file);
        result
    }

    fn mutate_locked<F>(
        &self,
        path: &Path,
        username: &str,
        enabled: bool,
        expected_fingerprint: Option<&str>,
        apply: F,
    ) -> Result<PolicyMutation, PolicyError>
    where
        F: FnOnce(&[String]) -> Result<(), PolicyError>,
    {
        let raw = std::fs::read(path)
            .map_err(|_| PolicyError::Unavailable("LDAP configuration cannot be read".into()))?;
        let current_fingerprint = hex::encode(Sha256::digest(&raw));
        if let Some(expected) = expected_fingerprint
            && expected != current_fingerprint
        {
            return Err(PolicyError::Conflict(
                "LDAP configuration changed; reload policy before retrying".into(),
            ));
        }
        let mut document: serde_norway::Value = serde_norway::from_slice(&raw)
            .map_err(|_| PolicyError::Invalid("LDAP configuration is not valid YAML".into()))?;
        let allowed = mutate_allowed(&mut document, username, enabled)?;
        if injected_failure("render") {
            return Err(PolicyError::Invalid(
                "LDAP configuration could not be rendered".into(),
            ));
        }
        let rendered = serde_norway::to_string(&document)
            .expect("a YAML value always serializes")
            .into_bytes();
        let backup_id = format!(
            "{}.bak-{}-{}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("ldapgate.yaml"),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
            &current_fingerprint[..12]
        );
        let backup = path.with_file_name(&backup_id);
        let mut backup_file = open_private_policy_file(&backup, true).map_err(|_| {
            PolicyError::Unavailable("LDAP configuration could not be replaced safely".into())
        })?;
        write_policy_file(&mut backup_file, &raw)?;
        sync_policy_file(&backup_file)?;
        write_temp_and_rename(path, &rendered, true)?;
        if let Err(error) = apply(&allowed) {
            let _ = write_temp_and_rename(path, &raw, false);
            return Err(error);
        }
        let new_fingerprint = hex::encode(Sha256::digest(&rendered));
        Ok(PolicyMutation {
            fingerprint: new_fingerprint,
            backup_id,
            allowed_users: allowed,
        })
    }
}

fn open_private_policy_file(path: &Path, truncate: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    if truncate {
        options.truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn write_temp_and_rename(
    path: &Path,
    bytes: &[u8],
    allow_fault_hooks: bool,
) -> Result<(), PolicyError> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("ldapgate.yaml");
    let temp = path.with_file_name(format!(".{file_name}.{}", std::process::id()));
    {
        let mut file = open_private_policy_file(&temp, true).map_err(|_| {
            PolicyError::Unavailable("LDAP configuration could not be replaced safely".into())
        })?;
        if allow_fault_hooks && injected_failure("write") {
            return Err(PolicyError::Unavailable(
                "LDAP configuration could not be replaced safely".into(),
            ));
        }
        write_policy_file(&mut file, bytes)?;
        if allow_fault_hooks && injected_failure("sync") {
            return Err(PolicyError::Unavailable(
                "LDAP configuration could not be replaced safely".into(),
            ));
        }
        sync_policy_file(&file)?;
    }
    #[cfg(feature = "test-faults")]
    if allow_fault_hooks {
        crate::crypto::wait_for_fault_hook_release("LAGUN_TEST_POLICY_RENAME_RENDEZVOUS", path);
    }
    #[cfg(not(feature = "test-faults"))]
    let _ = allow_fault_hooks;
    std::fs::rename(&temp, path).map_err(|_| {
        let _ = std::fs::remove_file(&temp);
        PolicyError::Unavailable("LDAP configuration could not be replaced safely".into())
    })
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn lock_policy_file(file: &std::fs::File) -> Result<(), PolicyError> {
    fs2::FileExt::lock_exclusive(file)
        .map_err(|_| PolicyError::Unavailable("LDAP configuration lock is unavailable".into()))
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn write_policy_file(file: &mut std::fs::File, rendered: &[u8]) -> Result<(), PolicyError> {
    use std::io::Write;
    file.write_all(rendered).map_err(|_| {
        PolicyError::Unavailable("LDAP configuration could not be replaced safely".into())
    })
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn sync_policy_file(file: &std::fs::File) -> Result<(), PolicyError> {
    file.sync_all().map_err(|_| {
        PolicyError::Unavailable("LDAP configuration could not be replaced safely".into())
    })
}

fn mutate_allowed(
    document: &mut serde_norway::Value,
    username: &str,
    enabled: bool,
) -> Result<Vec<String>, PolicyError> {
    let ldap = document.get_mut("ldap").ok_or_else(|| {
        PolicyError::Invalid("LDAP configuration must contain a mapping at ldap".into())
    })?;
    let key = serde_norway::Value::String("allowed_users".into());
    let value = ldap
        .as_mapping_mut()
        .and_then(|mapping| mapping.get_mut(&key))
        .ok_or_else(|| {
            PolicyError::Invalid(
                "LDAP policy mutation requires ldap.allowed_users to be a list".into(),
            )
        })?;
    let sequence = value.as_sequence().ok_or_else(|| {
        PolicyError::Invalid("LDAP policy mutation requires ldap.allowed_users to be a list".into())
    })?;
    let mut allowed: Vec<String> = sequence
        .iter()
        .filter_map(|item| item.as_str())
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect();
    let folded = username.to_lowercase();
    if enabled {
        if !allowed.iter().any(|item| item.to_lowercase() == folded) {
            allowed.push(username.to_string());
        }
    } else {
        allowed.retain(|item| item.to_lowercase() != folded);
    }
    *value = serde_norway::Value::Sequence(
        allowed
            .iter()
            .map(|item| serde_norway::Value::String(item.clone()))
            .collect(),
    );
    Ok(allowed)
}

fn allowed_list(document: &serde_norway::Value) -> Result<Vec<String>, PolicyError> {
    let ldap = document.get("ldap").ok_or_else(|| {
        PolicyError::Invalid("LDAP configuration must contain a mapping at ldap".into())
    })?;
    let value = ldap.get("allowed_users").ok_or_else(|| {
        PolicyError::Invalid("LDAP policy mutation requires ldap.allowed_users to be a list".into())
    })?;
    let sequence = value.as_sequence().ok_or_else(|| {
        PolicyError::Invalid("LDAP policy mutation requires ldap.allowed_users to be a list".into())
    })?;
    Ok(sequence
        .iter()
        .filter_map(|item| item.as_str())
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect())
}

pub fn valid_username(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && !value.contains('\0')
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod policy_tests {
    use super::*;

    fn policy(users: &[&str]) -> serde_norway::Value {
        serde_norway::Value::Mapping(
            [(
                serde_norway::Value::String("ldap".into()),
                serde_norway::Value::Mapping(
                    [(
                        serde_norway::Value::String("allowed_users".into()),
                        serde_norway::Value::Sequence(
                            users
                                .iter()
                                .map(|user| serde_norway::Value::String((*user).into()))
                                .collect(),
                        ),
                    )]
                    .into_iter()
                    .collect(),
                ),
            )]
            .into_iter()
            .collect(),
        )
    }

    #[test]
    fn mutate_allowed_adds_deduplicates_and_removes() {
        let mut document = policy(&["alice", " bob ", ""]);
        let allowed = mutate_allowed(&mut document, "Alice", true).expect("add");
        assert_eq!(allowed, vec!["alice", "bob"]);
        let allowed = mutate_allowed(&mut document, "alice", false).expect("remove");
        assert_eq!(allowed, vec!["bob"]);
        let allowed = mutate_allowed(&mut document, "ALICE", false).expect("remove case");
        assert_eq!(allowed, vec!["bob"]);
        assert_eq!(allowed_list(&document).expect("list"), vec!["bob"]);
    }

    #[test]
    fn policy_shapes_are_validated() {
        let mut missing = serde_norway::Value::Mapping(Default::default());
        assert!(mutate_allowed(&mut missing, "alice", true).is_err());
        assert!(allowed_list(&missing).is_err());
        let mut wrong = policy(&[]);
        wrong
            .get_mut("ldap")
            .and_then(|value| value.as_mapping_mut())
            .expect("ldap mapping")
            .insert(
                serde_norway::Value::String("allowed_users".into()),
                serde_norway::Value::String("alice".into()),
            );
        assert!(mutate_allowed(&mut wrong, "alice", true).is_err());
        assert!(allowed_list(&wrong).is_err());
        let mut missing_key = policy(&[]);
        missing_key
            .get_mut("ldap")
            .and_then(|value| value.as_mapping_mut())
            .expect("ldap mapping")
            .remove(serde_norway::Value::String("allowed_users".into()));
        assert!(mutate_allowed(&mut missing_key, "alice", true).is_err());
        assert!(allowed_list(&missing_key).is_err());
    }

    #[test]
    fn usernames_are_nonempty_and_bounded() {
        assert!(valid_username("alice"));
        assert!(!valid_username(""));
        assert!(!valid_username(&"x".repeat(129)));
        assert!(!valid_username("bad\0name"));
        assert!(valid_username(&"x".repeat(128)));
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::net::IpAddr;

    use axum::http::{HeaderMap, HeaderValue};
    use serial_test::serial;

    use super::*;

    fn ldap_config(path: PathBuf) -> LdapConfig {
        LdapConfig {
            config_path: path,
            trusted_proxies: vec!["127.0.0.0/8".parse().unwrap()],
            user_header: "x-forwarded-user".into(),
            admin_users: vec!["admin".into()],
            connections_config: None,
            proxy_mode: true,
        }
    }

    fn write_config(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn identities_enforce_required_username_and_admin() {
        let local = Identity::local();
        assert!(local.require_username().is_err());
        assert!(local.require_admin(true).is_err());
        assert!(local.require_admin(false).is_err());
        let user = Identity {
            username: Some("alice".into()),
            admin: false,
        };
        assert_eq!(user.require_username().unwrap(), "alice");
        assert!(user.require_admin(true).is_err());
        assert!(user.require_admin(false).is_err());
        let admin = Identity {
            username: Some("admin".into()),
            admin: true,
        };
        assert_eq!(admin.require_admin(true).unwrap(), "admin");
        assert!(admin.require_admin(false).is_err());
    }

    #[tokio::test]
    #[serial]
    async fn runtime_loads_policy_idle_timeout_and_authenticates() {
        let guard = EnvGuard::capture();
        guard.clear();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ldapgate.yaml");
        write_config(
            &path,
            "ldap:\n  allowed_users:\n    - alice\n    - bob\nproxy:\n  idle_timeout: 90\n",
        );
        let runtime = LdapRuntime::load(ldap_config(path.clone())).unwrap();
        assert_eq!(runtime.idle_timeout, 90);
        assert_eq!(runtime.allowed_users(), vec!["alice", "bob"]);
        assert_eq!(runtime.fingerprint().len(), 64);

        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-user", HeaderValue::from_static("admin"));
        let identity = runtime
            .authenticate(&headers, "127.0.0.1".parse::<IpAddr>().unwrap())
            .unwrap();
        assert_eq!(identity.username.as_deref(), Some("admin"));
        assert!(identity.admin);

        headers.insert("x-forwarded-user", HeaderValue::from_static("ADMIN"));
        assert!(
            runtime
                .authenticate(&headers, "127.0.0.1".parse::<IpAddr>().unwrap())
                .unwrap()
                .admin
        );

        // Untrusted peer, including an IPv6 loopback outside the configured list.
        for peer in ["192.0.2.1", "::1"] {
            let error = runtime
                .authenticate(&headers, peer.parse::<IpAddr>().unwrap())
                .unwrap_err();
            assert_eq!(error.status, axum::http::StatusCode::FORBIDDEN);
        }
        // Missing, empty, and oversized headers are rejected.
        for value in [None, Some(""), Some("   "), Some(&"x".repeat(257))] {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert("x-forwarded-user", HeaderValue::from_str(value).unwrap());
            }
            let error = runtime
                .authenticate(&headers, "127.0.0.1".parse::<IpAddr>().unwrap())
                .unwrap_err();
            assert_eq!(
                error.status,
                axum::http::StatusCode::UNAUTHORIZED,
                "{value:?}"
            );
        }

        runtime.apply_mutation(vec!["carol".into()], "fp".into());
        assert_eq!(runtime.allowed_users(), vec!["carol"]);
        assert_eq!(runtime.fingerprint(), "fp");

        // Environment override wins when it is a non-negative integer.
        guard.set("LAGUN_LDAP_IDLE_TIMEOUT", "12");
        let runtime = LdapRuntime::load(ldap_config(path.clone())).unwrap();
        assert_eq!(runtime.idle_timeout, 12);
        guard.set("LAGUN_LDAP_IDLE_TIMEOUT", "-1");
        let runtime = LdapRuntime::load(ldap_config(path.clone())).unwrap();
        assert_eq!(runtime.idle_timeout, 90);
        guard.set("LAGUN_LDAP_IDLE_TIMEOUT", "bad");
        let runtime = LdapRuntime::load(ldap_config(path.clone())).unwrap();
        assert_eq!(runtime.idle_timeout, 90);

        // No proxy section and no allowed_users list.
        write_config(&path, "ldap:\n  other: true\n");
        let runtime = LdapRuntime::load(ldap_config(path.clone())).unwrap();
        assert_eq!(runtime.idle_timeout, 0);
        assert!(runtime.allowed_users().is_empty());

        write_config(&path, "ldap:\n  allowed_users:\n    - 1\n    - alice\n");
        let runtime = LdapRuntime::load(ldap_config(path.clone())).unwrap();
        assert_eq!(runtime.allowed_users(), vec!["alice"]);

        write_config(&path, "proxy:\n  idle_timeout: 5\n");
        assert!(LdapRuntime::load(ldap_config(path.clone())).is_err());
        write_config(&path, "ldap: [");
        assert!(LdapRuntime::load(ldap_config(path.clone())).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(LdapRuntime::load(ldap_config(path.clone())).is_err());
    }

    #[test]
    fn policy_errors_render_their_message() {
        let errors = [
            PolicyError::Unavailable("unavailable".into()),
            PolicyError::Conflict("conflict".into()),
            PolicyError::Invalid("invalid".into()),
        ];
        for error in errors {
            assert_eq!(error.to_string(), error.message());
        }
        assert_eq!(
            LdapPolicyStore::new(None).path().unwrap_err().to_string(),
            "LDAP configuration path is not configured"
        );
    }

    #[tokio::test]
    async fn policy_snapshot_and_mutation_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ldapgate.yaml");
        write_config(
            &path,
            "ldap:\n  allowed_users:\n    - alice\n    - ' bob '\n    - ''\n",
        );
        let store = LdapPolicyStore::new(Some(path.clone()));
        let snapshot = store.snapshot().unwrap();
        assert_eq!(snapshot.allowed_users, vec!["alice", "bob"]);
        assert_eq!(snapshot.fingerprint.len(), 64);

        let mutation = store
            .mutate("carol", true, Some(&snapshot.fingerprint))
            .unwrap();
        assert_eq!(mutation.allowed_users, vec!["alice", "bob", "carol"]);
        assert_ne!(mutation.fingerprint, snapshot.fingerprint);
        assert!(mutation.backup_id.contains("ldapgate.yaml.bak-"));
        assert!(path.with_file_name(&mutation.backup_id).exists());
        assert!(directory.path().join(".ldapgate.yaml.lock").exists());

        let updated = store.snapshot().unwrap();
        assert_eq!(updated.allowed_users, vec!["alice", "bob", "carol"]);
        assert_eq!(updated.fingerprint, mutation.fingerprint);

        // Adding the same user is idempotent; removing is case-insensitive.
        let again = store.mutate("Carol", true, None).unwrap();
        assert_eq!(again.allowed_users, vec!["alice", "bob", "carol"]);
        let removed = store.mutate("ALICE", false, None).unwrap();
        assert_eq!(removed.allowed_users, vec!["bob", "carol"]);
        let removed = store.mutate("missing", false, None).unwrap();
        assert_eq!(removed.allowed_users, vec!["bob", "carol"]);

        // Stale fingerprints conflict without changing the file.
        let stale = store
            .mutate(
                "dave",
                true,
                Some("0000000000000000000000000000000000000000000000000000000000000000"),
            )
            .unwrap_err();
        assert!(matches!(stale, PolicyError::Conflict(_)));
        assert!(
            !store
                .snapshot()
                .unwrap()
                .allowed_users
                .contains(&"dave".into())
        );

        // Invalid YAML and invalid shapes are reported.
        write_config(&path, "ldap: [");
        assert!(store.snapshot().is_err());
        assert!(store.mutate("carol", true, None).is_err());
        write_config(&path, "ldap:\n  allowed_users: alice\n");
        assert!(store.snapshot().is_err());
        assert!(store.mutate("carol", true, None).is_err());
        write_config(&path, "other:\n  value: true\n");
        assert!(store.snapshot().is_err());
        assert!(store.mutate("carol", true, None).is_err());

        // Missing file and missing parent directory produce unavailable errors.
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            store.snapshot().unwrap_err(),
            PolicyError::Unavailable(_)
        ));
        assert!(matches!(
            store.mutate("carol", true, None).unwrap_err(),
            PolicyError::Unavailable(_)
        ));
        let missing_parent =
            LdapPolicyStore::new(Some(directory.path().join("missing").join("ldapgate.yaml")));
        assert!(matches!(
            missing_parent.mutate("carol", true, None).unwrap_err(),
            PolicyError::Unavailable(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_policy_directories_report_unavailable() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ldapgate.yaml");
        write_config(&path, "ldap:\n  allowed_users:\n    - alice\n");
        std::fs::write(directory.path().join(".ldapgate.yaml.lock"), "").unwrap();
        // The copy step cannot create the backup in a read-only directory.
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let store = LdapPolicyStore::new(Some(path.clone()));
        let result = store.mutate("bob", true, None);
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(result, Err(PolicyError::Unavailable(_))));

        // A directory occupying the temporary-file name fails the write step.
        let temp = path.with_file_name(format!(".ldapgate.yaml.{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        let result = store.mutate("bob", true, None);
        assert!(matches!(result, Err(PolicyError::Unavailable(_))));
        std::fs::remove_dir(&temp).unwrap();
    }

    #[test]
    fn injected_replacement_failures_are_reported() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ldapgate.yaml");
        write_config(&path, "ldap:\n  allowed_users:\n    - alice\n");
        let store = LdapPolicyStore::new(Some(path));
        for step in ["lock", "render", "write", "sync"] {
            set_injected_failure(Some(step));
            let result = store.mutate("bob", true, None);
            set_injected_failure(None);
            if step == "render" {
                assert!(
                    matches!(result, Err(PolicyError::Invalid(_))),
                    "{step}: {result:?}"
                );
            } else {
                assert!(
                    matches!(result, Err(PolicyError::Unavailable(_))),
                    "{step}: {result:?}"
                );
            }
        }
    }

    #[cfg(all(unix, feature = "test-faults"))]
    #[test]
    #[serial]
    fn rename_races_report_unavailable() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let signal_directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ldapgate.yaml");
        let signal = signal_directory.path().join("rename-signal");
        write_config(&path, "ldap:\n  allowed_users:\n    - alice\n");
        let store = LdapPolicyStore::new(Some(path.clone()));
        unsafe {
            std::env::set_var(
                "LAGUN_TEST_POLICY_RENAME_RENDEZVOUS",
                format!("{}\n{}", path.display(), signal.display()),
            )
        };
        let race_directory = directory.path().to_path_buf();
        let race_signal = signal.clone();
        let racer = std::thread::spawn(move || {
            crate::crypto::wait_for_fault_hook_signal(&race_signal);
            std::fs::set_permissions(&race_directory, std::fs::Permissions::from_mode(0o555))
                .unwrap();
            std::fs::remove_dir(&race_signal).unwrap();
        });
        let result = store.mutate("bob", true, None);
        racer.join().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        unsafe { std::env::remove_var("LAGUN_TEST_POLICY_RENAME_RENDEZVOUS") };
        assert!(matches!(result, Err(PolicyError::Unavailable(_))));
    }

    #[test]
    fn failed_live_apply_rolls_back_policy_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ldapgate.yaml");
        write_config(&path, "ldap:\n  allowed_users:\n    - alice\n");
        let store = LdapPolicyStore::new(Some(path.clone()));
        let result = store.mutate_with("alice", false, None, |_| {
            Err(PolicyError::Unavailable("rejected live".into()))
        });
        assert!(matches!(result, Err(PolicyError::Unavailable(_))));
        assert_eq!(store.snapshot().unwrap().allowed_users, vec!["alice"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_policy_files_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real.yaml");
        write_config(&real, "ldap:\n  allowed_users: []\n");
        let link = directory.path().join("link.yaml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let store = LdapPolicyStore::new(Some(link));
        assert!(matches!(
            store.snapshot().unwrap_err(),
            PolicyError::Unavailable(_)
        ));
        assert!(matches!(
            store.mutate("alice", true, None).unwrap_err(),
            PolicyError::Unavailable(_)
        ));
    }

    struct EnvGuard {
        saved: Vec<(String, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn capture() -> Self {
            let saved = ["LAGUN_LDAP_IDLE_TIMEOUT"]
                .iter()
                .map(|name| ((*name).to_string(), std::env::var_os(name)))
                .collect();
            Self { saved }
        }

        fn clear(&self) {
            unsafe { std::env::remove_var("LAGUN_LDAP_IDLE_TIMEOUT") };
        }

        fn set(&self, name: &str, value: &str) {
            unsafe { std::env::set_var(name, value) };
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
}
