# Releasing Lagun

Releases are built by **Actions → Release → Run workflow** with a tag such as
`v0.4.0`. The workflow checks that the tag matches `Cargo.toml`, builds the
self-contained Linux and macOS binaries with the `ldap` feature, builds one
platform wheel per target, and creates a GitHub Release with every artifact.

Before dispatching:

1. Set the version in `Cargo.toml`, `Cargo.lock`, `frontend/package.json`, and
   `frontend/package-lock.json` with `node scripts/release-version.mjs set <version>`.
2. Rebuild the committed bundle with `make frontend` and commit `static/`.
3. Update `CHANGELOG.md`.
4. Run `cargo fmt --all -- --check`, `cargo clippy --all-targets --features ldap -- -D warnings`,
   `cargo test`, and `cargo test --test integration -- --ignored --test-threads=1`.
5. Run `make e2e` with a local MariaDB.

The workflow does not bump versions or push commits. It publishes the exact
binary and wheel built from the dispatched commit.

## Targets

| Target | Runner |
| --- | --- |
| `x86_64-unknown-linux-gnu` | `ubuntu-24.04` |
| `aarch64-unknown-linux-gnu` | `ubuntu-24.04-arm` |
| `aarch64-apple-darwin` | `macos-15` |
| `x86_64-apple-darwin` | `macos-15-intel` |
| `x86_64-pc-windows-msvc` | `windows-2025` |

Each wheel installs into a fresh virtual environment and is tested twice: once
without LDAP and once with an LDAP config that must redirect to the login page.
