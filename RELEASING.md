# Releasing Lagun

Releases are built by **Actions → Release → Run workflow** with a tag such as
`v0.4.0`. The workflow builds the SPA, compiles the release binary for Linux
x86_64 and macOS arm64, and creates a GitHub Release with both binaries. The
frontend is embedded, so each artifact is a single executable.

Before dispatching:

1. Set the version in `Cargo.toml` and run `npm version <version> --no-git-tag-version`
   in `frontend/`.
2. Rebuild the committed bundle with `make frontend` and commit `static/`.
3. Update `CHANGELOG.md`.
4. Run `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`,
   `cargo test`, and `cargo test --test integration -- --ignored --test-threads=1`.
5. Run `make e2e` with a local MariaDB.
6. Confirm `tools/differential.py` still matches the Python baseline when a
   Python deployment is available.

The workflow does not bump versions or push commits. It publishes the exact
binary built from the dispatched commit.
