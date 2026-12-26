//! Credential encryption compatible with the Python implementation.
//!
//! Passwords are stored as Fernet tokens (AES-128-CBC + HMAC-SHA256). The
//! master key lives in the OS keyring under service `lagun`, account
//! `master_key`; when the keyring is unavailable it lives in
//! `~/.lagun/master.key` by default (overridable with
//! `LAGUN_MASTER_KEY_FILE`) with mode 0600. Config backups derive a second key
//! from a passphrase with PBKDF2-HMAC-SHA256 and 600,000 iterations.

use std::path::Path;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use fernet::Fernet;
use sha2::Sha256;
use tokio::sync::OnceCell;
use zeroize::Zeroizing;

use crate::config::CryptoConfig;
use crate::error::CredentialDecryptError;

pub const KDF_ITERATIONS: u32 = 600_000;
pub const KDF_NAME: &str = "pbkdf2-hmac-sha256";

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("the OS keyring and the key file are both unavailable: {0}")]
    Unavailable(String),
    #[error(
        "stored credentials cannot be decrypted — the master key changed since they were saved. Re-enter the password for this connection."
    )]
    Decrypt,
    #[error("the passphrase could not decrypt the backup")]
    Passphrase,
}

impl From<CryptoError> for CredentialDecryptError {
    fn from(_: CryptoError) -> Self {
        CredentialDecryptError
    }
}

#[derive(Clone)]
/// Cached Fernet instance. Loading is lazy so a headless host that never saves
/// a password can still serve reads, exactly like the Python server.
pub struct Crypto {
    config: CryptoConfig,
    fernet: Arc<OnceCell<Option<Arc<Fernet>>>>,
}

impl Crypto {
    pub fn new(config: CryptoConfig) -> Self {
        Self {
            config,
            fernet: Arc::new(OnceCell::new()),
        }
    }

    pub fn fallback_key_path(&self) -> &Path {
        &self.config.fallback_key_path
    }

    /// Load (or create) the master key. The keyring call blocks, so it runs on
    /// the blocking pool once and the result is cached for the process.
    pub async fn fernet(&self) -> Result<Arc<Fernet>, CryptoError> {
        let cached = self
            .fernet
            .get_or_init(|| async {
                let config = self.config.clone();
                let joined =
                    tokio::task::spawn_blocking(move || load_or_create_fernet(&config)).await;
                master_key_join(joined)
            })
            .await;
        cached
            .clone()
            .ok_or_else(|| CryptoError::Unavailable("master key unavailable".to_string()))
    }

    pub async fn encrypt_password(&self, password: &str) -> Result<String, CryptoError> {
        let fernet = self.fernet().await?;
        Ok(fernet.encrypt(password.as_bytes()))
    }

    pub async fn decrypt_password(
        &self,
        encrypted: &str,
    ) -> Result<Zeroizing<String>, CryptoError> {
        let fernet = self.fernet().await?;
        let plaintext = fernet
            .decrypt(encrypted)
            .map_err(|_| CryptoError::Decrypt)?;
        let text = String::from_utf8(plaintext).map_err(|_| CryptoError::Decrypt)?;
        Ok(Zeroizing::new(text))
    }
}

fn master_key_join(joined: Result<Option<Fernet>, tokio::task::JoinError>) -> Option<Arc<Fernet>> {
    match joined {
        Ok(result) => result.map(Arc::new),
        Err(error) => {
            tracing::error!(error = %error, "master key task failed");
            None
        }
    }
}

fn load_or_create_fernet(config: &CryptoConfig) -> Option<Fernet> {
    load_or_create_fernet_with(config, &OsKeyring)
}

fn load_or_create_fernet_with(config: &CryptoConfig, keyring: &dyn KeyringStore) -> Option<Fernet> {
    if config.disable_keyring {
        return file_fernet(config);
    }
    match load_keyring_key_with(config, keyring) {
        Ok(key) => match Fernet::new(&key) {
            Some(fernet) => return Some(fernet),
            None => tracing::warn!("the OS keyring holds a malformed Lagun master key"),
        },
        Err(error) => {
            let message = format!(
                "OS keyring unavailable; using {} instead. Keep that file private and stable — it decrypts every stored connection password.",
                config.fallback_key_path.display()
            );
            tracing::warn!(%error, "{message}");
        }
    }

    file_fernet(config)
}

fn file_fernet(config: &CryptoConfig) -> Option<Fernet> {
    let key = match read_or_create_key_file(&config.fallback_key_path) {
        Ok(key) => key,
        Err(error) => {
            let message = format!(
                "could not read or create the master key file at {}",
                config.fallback_key_path.display()
            );
            tracing::error!(%error, "{message}");
            return None;
        }
    };
    match Fernet::new(&key) {
        Some(fernet) => Some(fernet),
        None => {
            let message = format!(
                "the master key file at {} does not contain a valid Fernet key",
                config.fallback_key_path.display()
            );
            tracing::error!("{message}");
            None
        }
    }
}

trait KeyringStore {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, keyring::Error>;
    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), keyring::Error>;
}

struct OsKeyring;

#[cfg(target_os = "windows")]
impl KeyringStore for OsKeyring {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, keyring::Error> {
        let user_target = format!("{account}@{service}");
        for target in [service, user_target.as_str()] {
            if let Some(value) = keyring_password(
                keyring::Entry::new_with_target(target, service, account)?.get_password(),
            )? {
                return Ok(Some(value));
            }
        }
        keyring_password(keyring::Entry::new(service, account)?.get_password())
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), keyring::Error> {
        keyring::Entry::new_with_target(service, service, account)?.set_password(value)
    }
}

#[cfg(not(target_os = "windows"))]
impl KeyringStore for OsKeyring {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, keyring::Error> {
        keyring_password(keyring::Entry::new(service, account)?.get_password())
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), keyring::Error> {
        keyring::Entry::new(service, account)?.set_password(value)
    }
}

fn keyring_password(
    result: Result<String, keyring::Error>,
) -> Result<Option<String>, keyring::Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error),
    }
}

fn existing_valid_key_file(path: &Path) -> Option<String> {
    read_key_file(path)
        .ok()
        .flatten()
        .filter(|key| Fernet::new(key).is_some())
}

fn load_keyring_key_with(
    config: &CryptoConfig,
    keyring: &dyn KeyringStore,
) -> Result<String, keyring::Error> {
    match keyring.get(&config.keyring_service, &config.keyring_account)? {
        Some(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        Some(_) | None => {
            let key = existing_valid_key_file(&config.fallback_key_path)
                .unwrap_or_else(Fernet::generate_key);
            keyring.set(&config.keyring_service, &config.keyring_account, &key)?;
            Ok(key)
        }
    }
}

#[cfg(feature = "test-faults")]
pub(crate) fn wait_for_fault_hook_release(variable: &str, path: &Path) {
    let Ok(spec) = std::env::var(variable) else {
        return;
    };
    let (target, signal) = spec
        .split_once('\n')
        .expect("fault hook spec must contain a newline");
    if Path::new(target) != path {
        return;
    }
    let signal = std::path::PathBuf::from(signal);
    std::fs::create_dir(&signal).expect("create fault hook signal");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while signal.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "fault hook {variable} timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[cfg(all(test, feature = "test-faults"))]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) fn wait_for_fault_hook_signal(signal: &std::path::Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !signal.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "fault hook signal timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[cfg(unix)]
fn key_parent_metadata_is_allowed(mode: u32, owner: u32, effective_uid: u32) -> bool {
    mode & 0o022 == 0 && (owner == effective_uid || owner == 0)
}

#[cfg(unix)]
fn validate_key_parent(parent: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = std::fs::metadata(parent)?;
    let mode = metadata.permissions().mode();
    let owner = metadata.uid();
    let effective_uid = unsafe { libc::geteuid() };
    if !key_parent_metadata_is_allowed(mode, owner, effective_uid) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "master key parent directory {} must be owned by the service user or root and not be group- or world-writable",
                parent.display()
            ),
        ));
    }
    Ok(())
}

fn ensure_key_parent(parent: &Path) -> std::io::Result<()> {
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)?;
    #[cfg(unix)]
    validate_key_parent(parent)?;
    Ok(())
}

fn read_or_create_key_file(path: &Path) -> std::io::Result<String> {
    if let Some(parent) = path.parent() {
        ensure_key_parent(parent)?;
    }
    match read_key_file(path) {
        Ok(Some(key)) => return Ok(key),
        Ok(None) => {
            // An empty key file cannot be used. Remove it so the create path
            // below can install a fresh key.
            #[cfg(feature = "test-faults")]
            wait_for_fault_hook_release("LAGUN_TEST_KEY_FILE_REMOVE_RACE_RENDEZVOUS", path);
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    }

    #[cfg(feature = "test-faults")]
    wait_for_fault_hook_release("LAGUN_TEST_KEY_FILE_RACE_RENDEZVOUS", path);
    let generated = Fernet::generate_key();
    match create_key_file(path, &generated) {
        Ok(()) => Ok(generated),
        // Another process won the create race; its key is the one to use.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_key_file(path)?
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "empty master key file")
            }),
        Err(error) => Err(error),
    }
}

fn read_key_file(path: &Path) -> std::io::Result<Option<String>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(path)
            && metadata.permissions().mode() & 0o077 != 0
        {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
    match std::fs::read_to_string(path) {
        Ok(contents) => {
            let trimmed = contents.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn create_key_file(path: &Path, key: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(key.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Derive the Fernet key used by config backups.
pub fn derive_key(passphrase: &str, salt: &[u8]) -> String {
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2::pbkdf2_hmac::<Sha256>(passphrase.as_bytes(), salt, KDF_ITERATIONS, &mut key[..]);
    URL_SAFE.encode(&key[..])
}

pub fn fernet_from_passphrase(passphrase: &str, salt: &[u8]) -> Result<Fernet, CryptoError> {
    let key = derive_key(passphrase, salt);
    Fernet::new(&key).ok_or_else(|| CryptoError::Unavailable("bad derived key".into()))
}

pub fn encrypt_with_passphrase(
    password: &str,
    passphrase: &str,
    salt: &[u8],
) -> Result<String, CryptoError> {
    let fernet = fernet_from_passphrase(passphrase, salt)?;
    Ok(fernet.encrypt(password.as_bytes()))
}

pub fn decrypt_with_passphrase(
    token: &str,
    passphrase: &str,
    salt: &[u8],
) -> Result<Zeroizing<String>, CryptoError> {
    let fernet = fernet_from_passphrase(passphrase, salt)?;
    let plaintext = fernet.decrypt(token).map_err(|_| CryptoError::Passphrase)?;
    let text = String::from_utf8(plaintext).map_err(|_| CryptoError::Passphrase)?;
    Ok(Zeroizing::new(text))
}

pub fn encode_salt(salt: &[u8]) -> String {
    STANDARD.encode(salt)
}

pub fn decode_salt(encoded: &str) -> Result<Vec<u8>, CryptoError> {
    STANDARD
        .decode(encoded)
        .map_err(|_| CryptoError::Passphrase)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    use serial_test::serial;

    // Generated by the Python server's cryptography==47 implementation.
    // Kept under tests/ so the source scanner does not treat them as leaked keys.
    const PY_FIXTURE: &str = include_str!("../tests/fixtures/python-fernet.txt");

    fn py_fixture(line: usize) -> &'static str {
        PY_FIXTURE
            .lines()
            .nth(line)
            .expect("python fernet fixture line")
    }

    #[test]
    fn decrypts_a_python_token() {
        let fernet = Fernet::new(py_fixture(0)).unwrap();
        let plaintext = fernet.decrypt(py_fixture(1)).unwrap();
        assert_eq!(plaintext, b"p@ssw0rd");
    }

    #[test]
    fn decrypts_a_python_passphrase_token() {
        let salt: Vec<u8> = (0..16).collect();
        let key = derive_key("hunter2", &salt);
        assert_eq!(key, py_fixture(3));
        let plaintext = decrypt_with_passphrase(py_fixture(2), "hunter2", &salt).unwrap();
        assert_eq!(&*plaintext, "p@ssw0rd");
    }

    #[tokio::test]
    async fn clones_share_one_master_key() {
        let directory = tempfile::tempdir().unwrap();
        let config = CryptoConfig {
            keyring_service: "lagun-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: directory.path().join("master.key"),
            disable_keyring: true,
        };
        let first = Crypto::new(config.clone());
        let second = first.clone();
        let token = first.encrypt_password("secret").await.unwrap();
        let plaintext = second.decrypt_password(&token).await.unwrap();
        assert_eq!(&*plaintext, "secret");
    }

    #[test]
    fn round_trips_a_password() {
        let token = encrypt_with_passphrase("secret", "pass", b"0123456789abcdef").unwrap();
        let plain = decrypt_with_passphrase(&token, "pass", b"0123456789abcdef").unwrap();
        assert_eq!(&*plain, "secret");
        assert!(decrypt_with_passphrase(&token, "wrong", b"0123456789abcdef").is_err());
    }

    #[test]
    fn salts_round_trip_and_reject_invalid_base64() {
        assert_eq!(
            decode_salt(&encode_salt(b"0123456789abcdef")).unwrap(),
            b"0123456789abcdef"
        );
        assert!(decode_salt("not base64!").is_err());
    }

    #[test]
    fn file_fallback_creates_reuses_and_repairs_a_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("master.key");
        let config = CryptoConfig {
            keyring_service: "lagun-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: path.clone(),
            disable_keyring: true,
        };
        let first = file_fernet(&config).expect("create key");
        let key = std::fs::read_to_string(&path).unwrap();
        assert!(!key.trim().is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let second = file_fernet(&config).expect("reuse key");
        assert_eq!(second.decrypt(&first.encrypt(b"x")).unwrap(), b"x");

        std::fs::write(&path, "").unwrap();
        assert!(file_fernet(&config).is_some());
        std::fs::write(&path, "not-a-fernet-key").unwrap();
        assert!(file_fernet(&config).is_none());
    }

    #[tokio::test]
    async fn invalid_tokens_and_missing_keys_report_errors() {
        let directory = tempfile::tempdir().unwrap();
        let config = CryptoConfig {
            keyring_service: "lagun-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: directory.path().join("master.key"),
            disable_keyring: true,
        };
        let crypto = Crypto::new(config);
        assert!(crypto.decrypt_password("not-a-token").await.is_err());
        assert!(!crypto.fallback_key_path().as_os_str().is_empty());

        let missing = Crypto::new(CryptoConfig {
            keyring_service: "lagun-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: directory.path().join("missing-dir").join("key"),
            disable_keyring: true,
        });
        assert!(missing.encrypt_password("secret").await.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn key_parent_permissions_are_only_set_when_created() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let existing = directory.path().join("shared");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();

        let existing_key = existing.join("master.key");
        read_or_create_key_file(&existing_key).unwrap();
        assert_eq!(
            std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o755
        );

        let created_parent = directory.path().join("private");
        let created_key = created_parent.join("master.key");
        read_or_create_key_file(&created_key).unwrap();
        assert_eq!(
            std::fs::metadata(&created_parent)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn relative_key_filename_validates_current_directory() {
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;

        struct CwdGuard(PathBuf);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let _cwd_guard = CwdGuard(std::env::current_dir().unwrap());
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o770)).unwrap();
        std::env::set_current_dir(directory.path()).unwrap();

        let error = read_or_create_key_file(Path::new("master.key")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!directory.path().join("master.key").exists());

        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = read_or_create_key_file(Path::new("master.key")).unwrap();
        assert_eq!(key.len(), 44);
        assert_eq!(
            std::fs::metadata(directory.path().join("master.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn group_writable_key_parent_is_rejected_without_chmod() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let unsafe_parent = directory.path().join("group-writable");
        std::fs::create_dir(&unsafe_parent).unwrap();
        std::fs::set_permissions(&unsafe_parent, std::fs::Permissions::from_mode(0o770)).unwrap();

        let key_path = unsafe_parent.join("master.key");
        let error = read_or_create_key_file(&key_path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            std::fs::metadata(&unsafe_parent)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o770
        );
        assert!(!key_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn key_parent_metadata_permissions_and_owners_are_checked() {
        let effective_uid = 1000;
        assert!(key_parent_metadata_is_allowed(
            0o700,
            effective_uid,
            effective_uid
        ));
        assert!(key_parent_metadata_is_allowed(0o755, 0, effective_uid));
        assert!(!key_parent_metadata_is_allowed(
            0o770,
            effective_uid,
            effective_uid
        ));
        assert!(!key_parent_metadata_is_allowed(0o700, 1001, effective_uid));
    }

    #[cfg(unix)]
    #[test]
    fn key_file_permissions_are_repaired_and_directory_keys_fail() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("master.key");
        std::fs::write(&path, Fernet::generate_key()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_key_file(&path).unwrap().is_some());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            read_key_file(&directory.path().join("missing"))
                .unwrap()
                .is_none()
        );

        let key_directory = directory.path().join("keydir");
        std::fs::create_dir(&key_directory).unwrap();
        let config = CryptoConfig {
            keyring_service: "lagun-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: key_directory,
            disable_keyring: true,
        };
        assert!(file_fernet(&config).is_none());

        let readonly = directory.path().join("readonly");
        std::fs::create_dir(&readonly).unwrap();
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = read_or_create_key_file(&readonly.join("nested").join("master.key"));
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
        // A path without a parent component cannot be created.
        assert!(read_or_create_key_file(std::path::Path::new("/")).is_err());

        let empty_dir = directory.path().join("empty-readonly");
        std::fs::create_dir(&empty_dir).unwrap();
        let empty_key = empty_dir.join("master.key");
        std::fs::write(&empty_key, "").unwrap();
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("chflags")
                .args(["uchg", empty_key.to_str().unwrap()])
                .status()
                .unwrap();
            assert!(read_or_create_key_file(&empty_key).is_err());
            std::process::Command::new("chflags")
                .args(["nouchg", empty_key.to_str().unwrap()])
                .status()
                .unwrap();
            std::process::Command::new("chflags")
                .args(["uchg", empty_dir.to_str().unwrap()])
                .status()
                .unwrap();
            assert!(read_or_create_key_file(&empty_dir.join("missing.key")).is_err());
            std::process::Command::new("chflags")
                .args(["nouchg", empty_dir.to_str().unwrap()])
                .status()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn unavailable_master_keys_report_errors_and_are_cached() {
        let directory = tempfile::tempdir().unwrap();
        let config = CryptoConfig {
            keyring_service: "lagun-test".into(),
            keyring_account: "unused".into(),
            fallback_key_path: directory.path().to_path_buf(),
            disable_keyring: true,
        };
        let crypto = Crypto::new(config);
        assert!(crypto.encrypt_password("secret").await.is_err());
        assert!(crypto.encrypt_password("secret").await.is_err());
        assert!(crypto.decrypt_password("token").await.is_err());
        let _ = CredentialDecryptError::from(CryptoError::Decrypt);
        assert_eq!(
            CryptoError::Decrypt.to_string(),
            "stored credentials cannot be decrypted — the master key changed since they were saved. Re-enter the password for this connection."
        );
        assert!(CryptoError::Passphrase.to_string().contains("passphrase"));
    }

    #[test]
    fn passphrase_decryption_rejects_bad_tokens() {
        assert!(decrypt_with_passphrase("not-a-token", "pass", b"salt").is_err());
    }
    struct FakeKeyring {
        value: std::sync::Mutex<Option<String>>,
        fail_get: std::sync::atomic::AtomicBool,
        fail_set: std::sync::atomic::AtomicBool,
        sets: std::sync::atomic::AtomicUsize,
    }

    impl FakeKeyring {
        fn new(value: Option<&str>) -> Self {
            Self {
                value: std::sync::Mutex::new(value.map(str::to_string)),
                fail_get: std::sync::atomic::AtomicBool::new(false),
                fail_set: std::sync::atomic::AtomicBool::new(false),
                sets: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn fail_get() -> Self {
            let keyring = Self::new(None);
            keyring
                .fail_get
                .store(true, std::sync::atomic::Ordering::SeqCst);
            keyring
        }

        fn fail_set() -> Self {
            let keyring = Self::new(None);
            keyring
                .fail_set
                .store(true, std::sync::atomic::Ordering::SeqCst);
            keyring
        }
    }

    impl KeyringStore for FakeKeyring {
        fn get(&self, _: &str, _: &str) -> Result<Option<String>, keyring::Error> {
            if self.fail_get.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(keyring::Error::PlatformFailure(Box::new(
                    std::io::Error::other("keyring unavailable"),
                )));
            }
            Ok(self.value.lock().unwrap().clone())
        }

        fn set(&self, _: &str, _: &str, value: &str) -> Result<(), keyring::Error> {
            self.sets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_set.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(keyring::Error::PlatformFailure(Box::new(
                    std::io::Error::other("keyring read-only"),
                )));
            }
            *self.value.lock().unwrap() = Some(value.to_string());
            Ok(())
        }
    }

    fn config(directory: &tempfile::TempDir) -> CryptoConfig {
        CryptoConfig {
            keyring_service: "lagun-fake".into(),
            keyring_account: "master_key".into(),
            fallback_key_path: directory.path().join("master.key"),
            disable_keyring: false,
        }
    }

    #[test]
    fn keyring_loading_covers_existing_generated_and_failed_values() {
        let directory = tempfile::tempdir().unwrap();
        let config = config(&directory);
        let valid = FakeKeyring::new(Some(&Fernet::generate_key()));
        let key = load_keyring_key_with(&config, &valid).expect("existing");
        assert!(Fernet::new(&key).is_some());
        assert_eq!(valid.sets.load(std::sync::atomic::Ordering::SeqCst), 0);

        for keyring in [FakeKeyring::new(None), FakeKeyring::new(Some("  "))] {
            let key = load_keyring_key_with(&config, &keyring).expect("generated");
            assert!(Fernet::new(&key).is_some());
            assert_eq!(keyring.sets.load(std::sync::atomic::Ordering::SeqCst), 1);
        }

        assert!(load_keyring_key_with(&config, &FakeKeyring::fail_get()).is_err());
        assert!(load_keyring_key_with(&config, &FakeKeyring::fail_set()).is_err());

        assert!(load_or_create_fernet_with(&config, &FakeKeyring::fail_get()).is_some());
        assert!(load_or_create_fernet_with(&config, &FakeKeyring::fail_set()).is_some());
        assert!(
            load_or_create_fernet_with(&config, &FakeKeyring::new(Some("not-a-fernet-key")))
                .is_some()
        );
    }

    #[test]
    fn file_errors_and_invalid_keys_return_none() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = config(&directory);
        std::fs::create_dir_all(&config.fallback_key_path).unwrap();
        assert!(file_fernet(&config).is_none());

        let invalid = directory.path().join("invalid.key");
        std::fs::write(&invalid, "not-a-key").unwrap();
        config.fallback_key_path = invalid;
        assert!(file_fernet(&config).is_none());
    }

    #[test]
    fn valid_keyring_keys_load_directly() {
        let directory = tempfile::tempdir().unwrap();
        let config = config(&directory);
        let valid = FakeKeyring::new(Some(&Fernet::generate_key()));
        assert!(load_or_create_fernet_with(&config, &valid).is_some());
    }

    #[test]
    fn empty_keyring_adopts_existing_fallback_key_file_instead_of_rotating() {
        let directory = tempfile::tempdir().unwrap();
        let config = config(&directory);
        let pre_rust_key = Fernet::generate_key();
        std::fs::write(&config.fallback_key_path, &pre_rust_key).unwrap();
        let pre_rust_token = Fernet::new(&pre_rust_key).unwrap().encrypt(b"db-secret");

        let keyring = FakeKeyring::new(None);
        let fernet = load_or_create_fernet_with(&config, &keyring).expect("master key");
        assert_eq!(fernet.decrypt(&pre_rust_token).unwrap(), b"db-secret");
        assert_eq!(
            keyring.value.lock().unwrap().as_deref(),
            Some(pre_rust_key.as_str())
        );
        assert_eq!(
            std::fs::read_to_string(&config.fallback_key_path).unwrap(),
            pre_rust_key
        );

        // If the keyring write fails, file_fernet still loads the pre-Rust file.
        let readonly_keyring = FakeKeyring::fail_set();
        let fallback = load_or_create_fernet_with(&config, &readonly_keyring).expect("fallback");
        assert_eq!(fallback.decrypt(&pre_rust_token).unwrap(), b"db-secret");

        // Malformed fallback files are ignored and replaced with a fresh key in the keyring.
        std::fs::write(&config.fallback_key_path, "not-a-fernet-key").unwrap();
        let fresh_keyring = FakeKeyring::new(None);
        let fresh = load_keyring_key_with(&config, &fresh_keyring).expect("fresh key");
        assert_ne!(fresh, "not-a-fernet-key");
        assert!(Fernet::new(&fresh).is_some());
        assert_eq!(
            fresh_keyring.value.lock().unwrap().as_deref(),
            Some(fresh.as_str())
        );

        // Whitespace-padded keyring values are trimmed on read.
        let padded = FakeKeyring::new(Some(&format!("  {pre_rust_key}\n")));
        assert_eq!(
            load_keyring_key_with(&config, &padded).unwrap(),
            pre_rust_key
        );

        // Unreadable fallback paths (e.g. a directory) fall back to generating a key.
        let mut dir_config = config.clone();
        dir_config.fallback_key_path = directory.path().to_path_buf();
        let dir_key = load_keyring_key_with(&dir_config, &FakeKeyring::new(None)).expect("dir key");
        assert!(Fernet::new(&dir_key).is_some());
    }

    #[tokio::test]
    async fn master_key_task_join_failures_report_unavailable() {
        let joined = tokio::task::spawn_blocking(|| panic!("injected master key failure")).await;
        assert!(master_key_join(joined).is_none());
    }

    #[cfg(feature = "test-faults")]
    #[test]
    #[serial]
    fn key_file_creation_race_uses_the_winner() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("race.key");
        let signal = directory.path().join("race-signal");
        let winner = Fernet::generate_key();
        unsafe {
            std::env::set_var(
                "LAGUN_TEST_KEY_FILE_RACE_RENDEZVOUS",
                format!("{}\n{}", path.display(), signal.display()),
            )
        };
        let writer = {
            let path = path.clone();
            let signal = signal.clone();
            let winner = winner.clone();
            std::thread::spawn(move || {
                wait_for_fault_hook_signal(&signal);
                std::fs::write(path, winner).unwrap();
                std::fs::remove_dir(&signal).unwrap();
            })
        };
        let key = read_or_create_key_file(&path).unwrap();
        writer.join().unwrap();
        unsafe { std::env::remove_var("LAGUN_TEST_KEY_FILE_RACE_RENDEZVOUS") };
        assert_eq!(key, winner);

        let empty = directory.path().join("empty-race.key");
        let empty_signal = directory.path().join("empty-signal");
        unsafe {
            std::env::set_var(
                "LAGUN_TEST_KEY_FILE_RACE_RENDEZVOUS",
                format!("{}\n{}", empty.display(), empty_signal.display()),
            )
        };
        let writer = {
            let path = empty.clone();
            let signal = empty_signal.clone();
            std::thread::spawn(move || {
                wait_for_fault_hook_signal(&signal);
                std::fs::write(path, "").unwrap();
                std::fs::remove_dir(&signal).unwrap();
            })
        };
        let result = read_or_create_key_file(&empty);
        writer.join().unwrap();
        unsafe { std::env::remove_var("LAGUN_TEST_KEY_FILE_RACE_RENDEZVOUS") };
        assert!(result.is_err());

        // Another process may delete the empty file between the read and the
        // cleanup; the create path must still install a fresh key.
        let vanished = directory.path().join("vanished.key");
        let vanished_signal = directory.path().join("vanished-signal");
        std::fs::write(&vanished, "").unwrap();
        unsafe {
            std::env::set_var(
                "LAGUN_TEST_KEY_FILE_REMOVE_RACE_RENDEZVOUS",
                format!("{}\n{}", vanished.display(), vanished_signal.display()),
            )
        };
        let remover = {
            let path = vanished.clone();
            let signal = vanished_signal.clone();
            std::thread::spawn(move || {
                wait_for_fault_hook_signal(&signal);
                std::fs::remove_file(path).unwrap();
                std::fs::remove_dir(&signal).unwrap();
            })
        };
        let key = read_or_create_key_file(&vanished).unwrap();
        remover.join().unwrap();
        unsafe { std::env::remove_var("LAGUN_TEST_KEY_FILE_REMOVE_RACE_RENDEZVOUS") };
        assert!(Fernet::new(&key).is_some());
    }

    #[cfg(feature = "test-faults")]
    #[test]
    #[serial]
    fn key_file_races_surface_errors_other_than_missing_or_existing() {
        let directory = tempfile::tempdir().unwrap();

        // Replacing the empty key file with a directory makes remove_file fail
        // with an error other than NotFound.
        let remove_error = directory.path().join("remove-error.key");
        std::fs::write(&remove_error, "").unwrap();
        let remove_signal = directory.path().join("remove-signal");
        unsafe {
            std::env::set_var(
                "LAGUN_TEST_KEY_FILE_REMOVE_RACE_RENDEZVOUS",
                format!("{}\n{}", remove_error.display(), remove_signal.display()),
            )
        };
        let replacer = {
            let path = remove_error.clone();
            let signal = remove_signal.clone();
            std::thread::spawn(move || {
                wait_for_fault_hook_signal(&signal);
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
                std::fs::remove_dir(&signal).unwrap();
            })
        };
        // A different key path must skip the rendezvous.
        let other = directory.path().join("other.key");
        std::fs::write(&other, "").unwrap();
        assert!(read_or_create_key_file(&other).is_ok());
        assert!(read_or_create_key_file(&remove_error).is_err());
        replacer.join().unwrap();
        unsafe { std::env::remove_var("LAGUN_TEST_KEY_FILE_REMOVE_RACE_RENDEZVOUS") };

        // Removing the parent directory makes create_key_file fail with an
        // error other than AlreadyExists.
        let vanishing = directory.path().join("vanishing");
        std::fs::create_dir(&vanishing).unwrap();
        let create_error = vanishing.join("master.key");
        let create_signal = directory.path().join("create-signal");
        unsafe {
            std::env::set_var(
                "LAGUN_TEST_KEY_FILE_RACE_RENDEZVOUS",
                format!("{}\n{}", create_error.display(), create_signal.display()),
            )
        };
        let remover = {
            let parent = vanishing.clone();
            let signal = create_signal.clone();
            std::thread::spawn(move || {
                wait_for_fault_hook_signal(&signal);
                std::fs::remove_dir(&parent).unwrap();
                std::fs::remove_dir(&signal).unwrap();
            })
        };
        assert!(read_or_create_key_file(&create_error).is_err());
        remover.join().unwrap();
        unsafe { std::env::remove_var("LAGUN_TEST_KEY_FILE_RACE_RENDEZVOUS") };
    }

    #[test]
    #[serial]
    fn os_keyring_uses_the_mock_store_without_prompting() {
        keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
        let store = OsKeyring;
        let service = "lagun-test-os-keyring";
        let account = "account";
        assert_eq!(store.get(service, account).unwrap(), None);
        store.set(service, account, "secret").unwrap();
        // The mock credential store is per-entry, so a new entry starts empty.
        assert_eq!(store.get(service, account).unwrap(), None);
        assert_eq!(
            keyring_password(Ok("secret".to_string())).unwrap(),
            Some("secret".to_string())
        );
        assert_eq!(
            keyring_password(Err(keyring::Error::NoEntry)).unwrap(),
            None
        );
        let entry = keyring::Entry::new(service, "error").unwrap();
        let _mock = entry
            .get_credential()
            .downcast_ref::<keyring::mock::MockCredential>()
            .expect("mock credential");
        assert!(
            keyring_password(Err(keyring::Error::Invalid(
                "mock".to_string(),
                "error".to_string()
            )))
            .is_err()
        );
    }
}
