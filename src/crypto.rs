//! Credential encryption compatible with the Python implementation.
//!
//! Passwords are stored as Fernet tokens (AES-128-CBC + HMAC-SHA256). The
//! master key lives in the OS keyring under service `lagun`, account
//! `master_key`; when the keyring is unavailable it lives in
//! `~/.lagun/master.key` with mode 0600. Config backups derive a second key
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
                match tokio::task::spawn_blocking(move || load_or_create_fernet(&config)).await {
                    Ok(result) => result.map(Arc::new),
                    Err(error) => {
                        tracing::error!(error = %error, "master key task failed");
                        None
                    }
                }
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

fn load_or_create_fernet(config: &CryptoConfig) -> Option<Fernet> {
    if config.disable_keyring {
        return file_fernet(config);
    }
    match load_keyring_key(config) {
        Ok(Some(key)) => match Fernet::new(&key) {
            Some(fernet) => return Some(fernet),
            None => tracing::warn!("the OS keyring holds a malformed Lagun master key"),
        },
        Ok(None) => {}
        Err(error) => tracing::warn!(
            error = %error,
            "OS keyring unavailable; using {} instead. Keep that file private and stable — it decrypts every stored connection password.",
            config.fallback_key_path.display()
        ),
    }

    file_fernet(config)
}

fn file_fernet(config: &CryptoConfig) -> Option<Fernet> {
    let key = match read_or_create_key_file(&config.fallback_key_path) {
        Ok(key) => key,
        Err(error) => {
            tracing::error!(
                path = %config.fallback_key_path.display(),
                error = %error,
                "could not read or create the master key file"
            );
            return None;
        }
    };
    match Fernet::new(&key) {
        Some(fernet) => Some(fernet),
        None => {
            tracing::error!(
                path = %config.fallback_key_path.display(),
                "the master key file does not contain a valid Fernet key"
            );
            None
        }
    }
}

fn load_keyring_key(config: &CryptoConfig) -> Result<Option<String>, keyring::Error> {
    let entry = keyring::Entry::new(&config.keyring_service, &config.keyring_account)?;
    match entry.get_password() {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) => {
            let generated = Fernet::generate_key();
            entry.set_password(&generated)?;
            Ok(Some(generated))
        }
        Err(keyring::Error::NoEntry) => {
            let generated = Fernet::generate_key();
            entry.set_password(&generated)?;
            Ok(Some(generated))
        }
        Err(error) => Err(error),
    }
}

fn read_or_create_key_file(path: &Path) -> std::io::Result<String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    match read_key_file(path) {
        Ok(Some(key)) => return Ok(key),
        Ok(None) => {
            // An empty key file cannot be used. Remove it so the create path
            // below can install a fresh key.
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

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
mod tests {
    use super::*;

    // Generated by the Python server's cryptography==47 implementation.
    const PY_KEY: &str = "HiQHSf7YyiRi1LV41-bxH7jrijBbOgHROGmAKimLqGM=";
    const PY_TOKEN: &str = "gAAAAABrFPxvZY4_Kj5aP5F-lg-KQGzt0zNj0PgMkvmIIw_ToCYOHe8F3uLMhyzxUup2va-nD1lUG6HkezhRs7pUFUChugLRqQ==";
    const PY_PASSPHRASE_TOKEN: &str = "gAAAAABrFPxvbH_dfuP6Y2nc-UmGkLu9vdH9_leewSHCJvoyJCRs1HlXeWOfyaGicUPLzijaxx0pVhTR8L6KkHXOEeQB8Sf55Q==";
    const PY_DERIVED_KEY: &str = "DLXc8p3g-YckaHRcQh4U8q_mKKZKG7s9iuMf1yo8U8c=";

    #[test]
    fn decrypts_a_python_token() {
        let fernet = Fernet::new(PY_KEY).unwrap();
        let plaintext = fernet.decrypt(PY_TOKEN).unwrap();
        assert_eq!(plaintext, b"p@ssw0rd");
    }

    #[test]
    fn decrypts_a_python_passphrase_token() {
        let salt: Vec<u8> = (0..16).collect();
        let key = derive_key("hunter2", &salt);
        assert_eq!(key, PY_DERIVED_KEY);
        let plaintext = decrypt_with_passphrase(PY_PASSPHRASE_TOKEN, "hunter2", &salt).unwrap();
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

    #[test]
    fn passphrase_decryption_rejects_bad_tokens() {
        assert!(decrypt_with_passphrase("not-a-token", "pass", b"salt").is_err());
    }
}
