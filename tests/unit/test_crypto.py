"""Unit tests for lagun/db/crypto.py."""

import pytest
from cryptography.fernet import InvalidToken

from lagun.db.crypto import (
    encrypt_password,
    decrypt_password,
    derive_key_from_passphrase,
    encrypt_with_passphrase,
    decrypt_with_passphrase,
    ensure_private_dir,
)


def test_encrypt_decrypt_roundtrip():
    plain = "supersecret"
    assert decrypt_password(encrypt_password(plain)) == plain


def test_encrypt_produces_different_ciphertext_each_time():
    """Fernet uses a random IV so identical plaintexts produce different tokens."""
    enc1 = encrypt_password("same")
    enc2 = encrypt_password("same")
    assert enc1 != enc2


def test_decrypt_returns_original_string():
    for password in ("", "pass123", "p@$$w0rd!", "日本語"):
        assert decrypt_password(encrypt_password(password)) == password


def test_derive_key_is_deterministic():
    salt = b"\x00" * 16
    k1 = derive_key_from_passphrase("passphrase", salt)
    k2 = derive_key_from_passphrase("passphrase", salt)
    assert k1 == k2


def test_derive_key_differs_with_different_salt():
    k1 = derive_key_from_passphrase("same", b"salt1" + b"\x00" * 11)
    k2 = derive_key_from_passphrase("same", b"salt2" + b"\x00" * 11)
    assert k1 != k2


def test_derive_key_differs_with_different_passphrase():
    salt = b"\xaa" * 16
    k1 = derive_key_from_passphrase("pass1", salt)
    k2 = derive_key_from_passphrase("pass2", salt)
    assert k1 != k2


def test_encrypt_with_passphrase_roundtrip():
    salt = b"\x01" * 16
    plain = "my-db-password"
    passphrase = "user-chosen-passphrase"
    enc = encrypt_with_passphrase(plain, passphrase, salt)
    assert decrypt_with_passphrase(enc, passphrase, salt) == plain


def test_decrypt_with_wrong_passphrase_raises():
    salt = b"\x02" * 16
    enc = encrypt_with_passphrase("secret", "correct-pass", salt)
    with pytest.raises(InvalidToken):
        decrypt_with_passphrase(enc, "wrong-pass", salt)


def test_decrypt_with_wrong_salt_raises():
    enc = encrypt_with_passphrase("secret", "pass", b"\x03" * 16)
    with pytest.raises(InvalidToken):
        decrypt_with_passphrase(enc, "pass", b"\x04" * 16)


# ---------------------------------------------------------------------------
# Master key file permissions (S-13)
# ---------------------------------------------------------------------------


def _break_keyring(monkeypatch):
    """Force the file fallback by making the OS keyring unusable."""
    import sys
    import types

    fake = types.ModuleType("keyring")

    def _boom(*args, **kwargs):
        raise RuntimeError("no keyring backend")

    fake.get_password = _boom
    fake.set_password = _boom
    monkeypatch.setitem(sys.modules, "keyring", fake)


def _working_keyring(monkeypatch, stored):
    """Install a fake OS keyring returning `stored` and count lookups."""
    import sys
    import types

    calls = {"get": 0, "set": 0}
    fake = types.ModuleType("keyring")

    def _get(service, account):
        calls["get"] += 1
        return stored

    def _set(service, account, password):
        calls["set"] += 1

    fake.get_password = _get
    fake.set_password = _set
    monkeypatch.setitem(sys.modules, "keyring", fake)
    return calls


def test_fallback_key_file_is_private_from_creation(monkeypatch, tmp_path):
    import stat

    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    key_path = tmp_path / "nested" / "deeper" / "master.key"
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", key_path)

    key = crypto._get_or_create_master_key()

    assert key_path.read_bytes().strip() == key
    assert stat.S_IMODE(key_path.stat().st_mode) == 0o600
    assert stat.S_IMODE(key_path.parent.stat().st_mode) == 0o700
    assert stat.S_IMODE(key_path.parent.parent.stat().st_mode) == 0o700
    assert [path.name for path in key_path.parent.iterdir()] == ["master.key"]


def test_existing_world_readable_key_file_is_tightened(monkeypatch, tmp_path):
    import stat

    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    key_path = tmp_path / "master.key"
    key_path.write_bytes(b"existing-key")
    key_path.chmod(0o644)
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", key_path)

    assert crypto._get_or_create_master_key() == b"existing-key"
    assert stat.S_IMODE(key_path.stat().st_mode) == 0o600


def test_master_key_file_env_override_creates_custom_file(monkeypatch, tmp_path):
    import stat

    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    monkeypatch.delenv("LAGUN_DISABLE_KEYRING", raising=False)
    monkeypatch.setenv("HOME", str(tmp_path))
    key_path = tmp_path / "keys" / "master.key"
    monkeypatch.setenv("LAGUN_MASTER_KEY_FILE", "  ~/keys/master.key  ")

    key = crypto._get_or_create_master_key()

    assert key_path.read_bytes().strip() == key
    assert stat.S_IMODE(key_path.stat().st_mode) == 0o600
    assert stat.S_IMODE(key_path.parent.stat().st_mode) == 0o700
    assert not (tmp_path / "master.key").exists()


def test_keyring_wins_over_master_key_file_env(monkeypatch, tmp_path):
    import lagun.db.crypto as crypto

    stored = crypto.Fernet.generate_key()
    monkeypatch.delenv("LAGUN_DISABLE_KEYRING", raising=False)
    calls = _working_keyring(monkeypatch, stored.decode())
    key_path = tmp_path / "override" / "master.key"
    monkeypatch.setenv("LAGUN_MASTER_KEY_FILE", str(key_path))

    assert crypto._get_or_create_master_key() == stored
    assert calls == {"get": 1, "set": 0}
    assert not key_path.exists()


def test_disable_keyring_skips_keyring_and_uses_env_path(
    monkeypatch, tmp_path, caplog
):
    import logging
    import stat

    import lagun.db.crypto as crypto

    stored = crypto.Fernet.generate_key()
    calls = _working_keyring(monkeypatch, stored.decode())
    key_path = tmp_path / "headless" / "master.key"
    monkeypatch.setenv("LAGUN_MASTER_KEY_FILE", str(key_path))
    monkeypatch.setenv("LAGUN_DISABLE_KEYRING", "1")

    with caplog.at_level(logging.WARNING):
        key = crypto._get_or_create_master_key()

    assert calls == {"get": 0, "set": 0}
    assert key != stored
    assert key_path.read_bytes().strip() == key
    assert stat.S_IMODE(key_path.stat().st_mode) == 0o600
    assert stat.S_IMODE(key_path.parent.stat().st_mode) == 0o700
    assert "OS keyring unavailable" not in caplog.text


def test_group_writable_key_parent_is_rejected_without_chmod(monkeypatch, tmp_path):
    import stat

    import lagun.db.crypto as crypto

    unsafe_parent = tmp_path / "group-writable"
    unsafe_parent.mkdir()
    unsafe_parent.chmod(0o770)
    key_path = unsafe_parent / "master.key"
    monkeypatch.setenv("LAGUN_MASTER_KEY_FILE", str(key_path))

    with pytest.raises(PermissionError):
        crypto._get_or_create_master_key()

    assert stat.S_IMODE(unsafe_parent.stat().st_mode) == 0o770
    assert not key_path.exists()


def test_existing_private_key_file_is_reused(monkeypatch, tmp_path):
    import stat

    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    key_path = tmp_path / "master.key"
    key_path.write_bytes(b"existing-key")
    key_path.chmod(0o600)
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", key_path)

    assert crypto._get_or_create_master_key() == b"existing-key"
    assert stat.S_IMODE(key_path.stat().st_mode) == 0o600


def test_group_writable_key_file_is_rejected(monkeypatch, tmp_path):
    import stat

    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    key_path = tmp_path / "master.key"
    key_path.write_bytes(b"existing-key")
    key_path.chmod(0o660)
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", key_path)

    with pytest.raises(PermissionError):
        crypto._get_or_create_master_key()

    assert key_path.read_bytes() == b"existing-key"
    assert stat.S_IMODE(key_path.stat().st_mode) == 0o660


def test_failed_key_file_chmod_logs_and_still_loads(monkeypatch, tmp_path, caplog):
    import logging
    import stat

    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    key_path = tmp_path / "master.key"
    key_path.write_bytes(b"existing-key")
    key_path.chmod(0o644)
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", key_path)

    def deny_chmod(_fd, _mode):
        raise PermissionError("read-only file")

    monkeypatch.setattr(crypto.os, "fchmod", deny_chmod)

    with caplog.at_level(logging.WARNING, logger="lagun.db.crypto"):
        assert crypto._get_or_create_master_key() == b"existing-key"

    assert "could not tighten permissions on master key file" in caplog.text
    assert stat.S_IMODE(key_path.stat().st_mode) == 0o644


def test_master_key_symlink_is_read(monkeypatch, tmp_path):
    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    real_key = tmp_path / "real.key"
    real_key.write_bytes(b"existing-key")
    real_key.chmod(0o600)
    mount = tmp_path / "mount"
    mount.mkdir()
    link = mount / "master.key"
    link.symlink_to(real_key)
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", link)

    assert crypto._get_or_create_master_key() == b"existing-key"


def test_create_race_reads_the_winner_key(monkeypatch, tmp_path):
    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    key_path = tmp_path / "master.key"
    winner = crypto.Fernet.generate_key()
    key_path.write_bytes(winner)
    key_path.chmod(0o600)
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", key_path)
    original_read = crypto._read_key_file
    reads = 0

    def flaky_read(parent_fd, key_name, path):
        nonlocal reads
        reads += 1
        if reads == 1:
            raise FileNotFoundError(path)
        return original_read(parent_fd, key_name, path)

    monkeypatch.setattr(crypto, "_read_key_file", flaky_read)

    assert crypto._get_or_create_master_key() == winner.strip()
    assert reads == 2
    assert list(tmp_path.glob(".master.key.*.tmp")) == []


def test_key_creation_stays_anchored_to_validated_parent(monkeypatch, tmp_path):
    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    keys = tmp_path / "keys"
    keys.mkdir()
    keys.chmod(0o700)
    key_path = keys / "master.key"
    monkeypatch.setenv("LAGUN_MASTER_KEY_FILE", str(key_path))
    original_validate = crypto._validate_key_parent

    def swap_after_validate(info, parent):
        original_validate(info, parent)
        parent.rename(parent.with_name("validated-keys"))
        parent.mkdir(mode=0o700)

    monkeypatch.setattr(crypto, "_validate_key_parent", swap_after_validate)

    key = crypto._get_or_create_master_key()

    assert not key_path.exists()
    assert (tmp_path / "validated-keys" / "master.key").read_bytes().strip() == key


def test_key_read_stays_anchored_to_validated_parent(monkeypatch, tmp_path):
    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    keys = tmp_path / "keys"
    keys.mkdir()
    keys.chmod(0o700)
    key_path = keys / "master.key"
    key_path.write_bytes(b"trusted-key")
    key_path.chmod(0o600)
    monkeypatch.setenv("LAGUN_MASTER_KEY_FILE", str(key_path))
    original_validate = crypto._validate_key_parent

    def swap_after_validate(info, parent):
        original_validate(info, parent)
        parent.rename(parent.with_name("validated-keys"))
        parent.mkdir(mode=0o700)
        (parent / "master.key").write_bytes(b"replacement-key")

    monkeypatch.setattr(crypto, "_validate_key_parent", swap_after_validate)

    assert crypto._get_or_create_master_key() == b"trusted-key"


def test_key_parent_creation_race_recovers(monkeypatch, tmp_path):
    import os

    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    key_path = tmp_path / "racy" / "master.key"
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", key_path)
    real_mkdir = os.mkdir
    calls = 0

    def racing_mkdir(name, mode=0o777, *, dir_fd=None):
        nonlocal calls
        calls += 1
        real_mkdir(name, mode, dir_fd=dir_fd)
        raise FileExistsError(name)

    monkeypatch.setattr(crypto.os, "mkdir", racing_mkdir)

    key = crypto._get_or_create_master_key()

    assert key_path.read_bytes().strip() == key
    assert calls == 1


def test_default_group_writable_parent_is_tightened(monkeypatch, tmp_path):
    import stat

    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    key_path = tmp_path / ".lagun" / "master.key"
    key_path.parent.mkdir()
    key_path.parent.chmod(0o775)
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", key_path)

    key = crypto._get_or_create_master_key()

    assert key_path.read_bytes().strip() == key
    assert stat.S_IMODE(key_path.parent.stat().st_mode) == 0o700


def test_ensure_private_dir_creates_ancestors_and_preserves_existing(tmp_path):
    import stat

    target = tmp_path / "first" / "second"
    ensure_private_dir(target)
    assert stat.S_IMODE(target.stat().st_mode) == 0o700
    assert stat.S_IMODE(target.parent.stat().st_mode) == 0o700

    target.chmod(0o755)
    ensure_private_dir(target)
    assert stat.S_IMODE(target.stat().st_mode) == 0o755


def test_safe_existing_parent_permissions_are_preserved(monkeypatch, tmp_path):
    import stat

    import lagun.db.crypto as crypto

    safe_parent = tmp_path / "safe"
    safe_parent.mkdir()
    safe_parent.chmod(0o755)
    key_path = safe_parent / "master.key"
    monkeypatch.setenv("LAGUN_MASTER_KEY_FILE", str(key_path))

    key = crypto._get_or_create_master_key()

    assert key_path.read_bytes().strip() == key
    assert stat.S_IMODE(safe_parent.stat().st_mode) == 0o755


def test_whitespace_master_key_file_env_uses_fallback(monkeypatch, tmp_path):
    import lagun.db.crypto as crypto

    _break_keyring(monkeypatch)
    fallback_path = tmp_path / "fallback" / "master.key"
    monkeypatch.setattr(crypto, "_FALLBACK_PATH", fallback_path)
    monkeypatch.setenv("LAGUN_MASTER_KEY_FILE", "   \t ")

    key = crypto._get_or_create_master_key()

    assert fallback_path.read_bytes().strip() == key


def test_decrypt_failure_is_reported_as_a_typed_error():
    """A changed master key must not surface as an opaque InvalidToken."""
    import lagun.db.crypto as crypto
    from lagun.db.crypto import CredentialDecryptError

    other = crypto.Fernet(crypto.Fernet.generate_key()).encrypt(b"secret").decode()
    with pytest.raises(CredentialDecryptError):
        decrypt_password(other)
