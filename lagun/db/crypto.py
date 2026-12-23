"""Credential encryption using Fernet + OS keychain master key."""

import base64
import logging
import os
import secrets
import stat
from pathlib import Path

from cryptography.fernet import Fernet, InvalidToken
from cryptography.hazmat.primitives.kdf.pbkdf2 import PBKDF2HMAC
from cryptography.hazmat.primitives import hashes

_log = logging.getLogger(__name__)

_KEY_SERVICE = "lagun"
_KEY_ACCOUNT = "master_key"
_FALLBACK_PATH = Path.home() / ".lagun" / "master.key"


def _master_key_path() -> Path:
    """Resolve the fallback master-key file, honouring LAGUN_MASTER_KEY_FILE."""
    override = os.environ.get("LAGUN_MASTER_KEY_FILE", "").strip()
    if override:
        return Path(override).expanduser()
    return _FALLBACK_PATH


def _keyring_disabled() -> bool:
    """Match the Rust server: a set, non-empty value disables the keyring."""
    return os.environ.get("LAGUN_DISABLE_KEYRING", "") != ""


def ensure_private_dir(path: Path) -> None:
    """Create missing directories with mode 0700, including ancestors."""
    missing: list[Path] = []
    current = path
    while not current.exists():
        missing.append(current)
        current = current.parent
    for directory in reversed(missing):
        directory.mkdir(mode=0o700, exist_ok=True)


_DIR_FLAGS = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0)


def _validate_key_parent(info: os.stat_result, parent: Path) -> None:
    """Reject existing parent directories that untrusted users can modify."""
    if info.st_mode & 0o022 or info.st_uid not in (os.geteuid(), 0):
        raise PermissionError(
            f"master key parent directory {parent} must be owned by the service "
            "account or root and not be group- or world-writable"
        )


def _open_key_parent(key_path: Path, *, tighten_private: bool) -> tuple[int, str]:
    """Open the key parent directory and keep later file access anchored to it."""
    absolute_path = Path(os.path.abspath(key_path))
    parent = absolute_path.parent
    dir_fd = os.open("/", _DIR_FLAGS)
    try:
        for component in parent.parts[1:]:
            try:
                next_fd = os.open(component, _DIR_FLAGS, dir_fd=dir_fd)
            except FileNotFoundError:
                try:
                    os.mkdir(component, 0o700, dir_fd=dir_fd)
                except FileExistsError:
                    pass
                next_fd = os.open(component, _DIR_FLAGS, dir_fd=dir_fd)
            os.close(dir_fd)
            dir_fd = next_fd
        info = os.fstat(dir_fd)
        if tighten_private and info.st_uid == os.geteuid() and info.st_mode & 0o022:
            os.fchmod(dir_fd, 0o700)
            info = os.fstat(dir_fd)
        _validate_key_parent(info, parent)
        return dir_fd, absolute_path.name
    except BaseException:
        os.close(dir_fd)
        raise


def _read_key_file(parent_fd: int, key_name: str, key_path: Path) -> bytes:
    """Read an existing key file through the validated parent descriptor."""
    fd = os.open(key_name, os.O_RDONLY, dir_fd=parent_fd)
    try:
        mode = stat.S_IMODE(os.fstat(fd).st_mode)
        if mode & 0o022:
            raise PermissionError(
                f"master key file {key_path} must not be group- or world-writable"
            )
        if mode & 0o077:
            try:
                os.fchmod(fd, 0o600)
            except OSError as exc:
                _log.warning(
                    "could not tighten permissions on master key file %s: %s",
                    key_path,
                    exc,
                )
        with os.fdopen(fd, "rb") as handle:
            fd = -1
            return handle.read().strip()
    finally:
        if fd != -1:
            os.close(fd)


def _create_key_file(parent_fd: int, key_name: str, key: bytes) -> None:
    """Publish a complete key file atomically from a same-directory temporary file."""
    temp_name = f".{key_name}.{os.getpid()}.{secrets.token_hex(8)}.tmp"
    fd = os.open(
        temp_name,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL,
        0o600,
        dir_fd=parent_fd,
    )
    try:
        try:
            remaining = key
            while remaining:
                written = os.write(fd, remaining)
                remaining = remaining[written:]
            os.fsync(fd)
        finally:
            os.close(fd)
        os.link(
            temp_name,
            key_name,
            src_dir_fd=parent_fd,
            dst_dir_fd=parent_fd,
        )
    finally:
        os.unlink(temp_name, dir_fd=parent_fd)


class CredentialDecryptError(RuntimeError):
    """Stored credentials cannot be decrypted with the current master key."""


def _get_or_create_master_key() -> bytes:
    """Retrieve the master key from the OS keyring, falling back to a private file."""
    key_path = _master_key_path()
    if not _keyring_disabled():
        try:
            import keyring

            stored = keyring.get_password(_KEY_SERVICE, _KEY_ACCOUNT)
            if stored:
                return stored.encode()
            key = Fernet.generate_key()
            keyring.set_password(_KEY_SERVICE, _KEY_ACCOUNT, key.decode())
            return key
        except Exception as exc:
            # Silent fallback would hide the weaker storage mode, and an operator who
            # believes the keyring is in use would not know the file is the real key.
            _log.warning(
                "OS keyring unavailable (%s); using %s instead. Keep that file "
                "private and stable — it decrypts every stored connection password.",
                exc,
                key_path,
            )

    parent_fd, key_name = _open_key_parent(
        key_path, tighten_private=key_path == _FALLBACK_PATH
    )
    try:
        try:
            return _read_key_file(parent_fd, key_name, key_path)
        except FileNotFoundError:
            key = Fernet.generate_key()
            try:
                _create_key_file(parent_fd, key_name, key)
            except FileExistsError:
                return _read_key_file(parent_fd, key_name, key_path)
            return key
    finally:
        os.close(parent_fd)


_fernet: Fernet | None = None


def _get_fernet() -> Fernet:
    global _fernet
    if _fernet is None:
        _fernet = Fernet(_get_or_create_master_key())
    return _fernet


def encrypt_password(password: str) -> str:
    """Encrypt a password and return a base64 string."""
    return _get_fernet().encrypt(password.encode()).decode()


def decrypt_password(encrypted: str) -> str:
    """Decrypt an encrypted password string.

    Raises :class:`CredentialDecryptError` when the master key no longer matches
    the stored ciphertext (for example a deployment that switched between the
    keyring and the file fallback), so callers can report something actionable
    instead of an opaque 500.
    """
    try:
        return _get_fernet().decrypt(encrypted.encode()).decode()
    except InvalidToken as exc:
        raise CredentialDecryptError(
            "Stored credentials cannot be decrypted — the master key changed "
            "since they were saved. Re-enter the password for this connection."
        ) from exc


_KDF_ITERATIONS = 600_000


def derive_key_from_passphrase(passphrase: str, salt: bytes) -> bytes:
    """Derive a Fernet-compatible key from a passphrase using PBKDF2-HMAC-SHA256."""
    kdf = PBKDF2HMAC(
        algorithm=hashes.SHA256(),
        length=32,
        salt=salt,
        iterations=_KDF_ITERATIONS,
    )
    return base64.urlsafe_b64encode(kdf.derive(passphrase.encode("utf-8")))


def encrypt_with_passphrase(password: str, passphrase: str, salt: bytes) -> str:
    """Encrypt a password with a key derived from passphrase+salt."""
    return (
        Fernet(derive_key_from_passphrase(passphrase, salt))
        .encrypt(password.encode())
        .decode()
    )


def decrypt_with_passphrase(encrypted: str, passphrase: str, salt: bytes) -> str:
    """Decrypt a token produced by encrypt_with_passphrase. Raises InvalidToken on wrong passphrase."""
    return (
        Fernet(derive_key_from_passphrase(passphrase, salt))
        .decrypt(encrypted.encode())
        .decode()
    )
