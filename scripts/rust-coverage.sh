#!/usr/bin/env bash
# Combined Rust coverage: unit, live integration, and Playwright backend paths.
#
# Requires the nightly toolchain, cargo-llvm-cov, a local MariaDB, and installed
# frontend/e2e dependencies. Writes a text summary and coverage/rust-lcov.info.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
TARGET="$ROOT/target/llvm-cov-target"
SYSROOT="$(rustc +nightly --print sysroot)"
LLVM_BIN="$SYSROOT/lib/rustlib/$(rustc +nightly -vV | sed -n 's/^host: //p')/bin"
SERVER_PID=""

stop_services() {
  if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
    kill -TERM "$SERVER_PID" 2>/dev/null || true
    for _ in {1..100}; do
      kill -0 "$SERVER_PID" 2>/dev/null || break
      sleep 0.1
    done
    kill -KILL "$SERVER_PID" 2>/dev/null || true
  fi
  "$ROOT/scripts/e2e-mysql.sh" stop >/dev/null 2>&1 || true
}
trap stop_services EXIT

cargo +nightly llvm-cov clean --workspace
rm -rf "$TARGET/debug/build/lagun"
cargo +nightly llvm-cov --branch --no-report --features test-faults --lib
cargo +nightly llvm-cov --branch --no-report --features test-faults --test integration -- --ignored --test-threads=1
# The release binary compiles the embedded LDAP middleware. Cover that build
# too, or Sonar counts every feature-gated file as uncovered.
cargo +nightly llvm-cov --branch --no-report --features ldap,test-faults --lib
cargo +nightly llvm-cov --branch --no-report --features ldap,test-faults --test integration -- embedded_ldap_login_and_admin_policy_are_live --ignored --test-threads=1

SERVER_BIN="$(
  find "$TARGET/debug/build/lagun" -path '*/out/*' -type f -perm -111 -name 'lagun' \
    -print0 2>/dev/null | xargs -0 ls -t 2>/dev/null | head -n1
)"
if [[ -z "$SERVER_BIN" || ! -x "$SERVER_BIN" ]]; then
  echo "error: no instrumented debug server binary was produced" >&2
  exit 1
fi

if lsof -nP -iTCP:8080 -sTCP:LISTEN >/dev/null 2>&1; then
  echo "error: port 8080 is already in use" >&2
  exit 1
fi

rm -f e2e/.lagun-e2e.db e2e/.lagun-e2e.db-wal e2e/.lagun-e2e.db-shm
rm -f "$TARGET"/e2e-*.profraw

"$ROOT/scripts/e2e-mysql.sh" start
LLVM_PROFILE_FILE="$TARGET/e2e-%p.profraw" \
  LAGUN_DB=e2e/.lagun-e2e.db \
  LAGUN_DISABLE_KEYRING=1 \
  "$SERVER_BIN" serve --port 8080 --open --reload \
  >"$TARGET/e2e-server.log" 2>&1 &
SERVER_PID=$!

for _ in {1..200}; do
  if curl -sf http://127.0.0.1:8080/healthz >/dev/null; then break; fi
  sleep 0.1
done
if ! curl -sf http://127.0.0.1:8080/healthz >/dev/null; then
  echo "error: coverage server did not become ready; see $TARGET/e2e-server.log" >&2
  exit 1
fi
# Let the delayed browser-open task run with the test hook that skips opening.
sleep 2

E2E_STATUS=0
if [[ "${LAGUN_PLAYWRIGHT_DOCKER:-}" == "1" ]]; then
  PW_VERSION="$(node -p 'require("./e2e/package-lock.json").packages["node_modules/@playwright/test"].version')"
  docker run --rm --ipc=host --network=host \
    --user "$(id -u):$(id -g)" \
    --env HOME=/tmp \
    --env CI=true \
    --env E2E_MYSQL_PORT=3308 \
    --volume "$ROOT:$ROOT" \
    --workdir "$ROOT/e2e" \
    "mcr.microsoft.com/playwright:v${PW_VERSION}-noble" \
    npx playwright test --reporter=line --retries=1 || E2E_STATUS=$?
else
  (
    cd e2e
    E2E_MYSQL_PORT=3308 npx playwright test --reporter=line --retries=1
  ) || E2E_STATUS=$?
fi

kill -TERM "$SERVER_PID"
for _ in {1..200}; do
  kill -0 "$SERVER_PID" 2>/dev/null || break
  sleep 0.1
done
wait "$SERVER_PID" 2>/dev/null || true
SERVER_PID=""
"$ROOT/scripts/e2e-mysql.sh" stop >/dev/null 2>&1

PROFILES=()
while IFS= read -r profile; do PROFILES+=("$profile"); done < <(
  find "$TARGET" -maxdepth 1 -name '*.profraw' -size +0c
)
if [[ "${#PROFILES[@]}" -eq 0 ]]; then
  echo "error: no coverage profiles were produced" >&2
  exit 1
fi
"$LLVM_BIN/llvm-profdata" merge -sparse "${PROFILES[@]}" -o "$TARGET/combined.profdata"

OBJECTS=()
while IFS= read -r object; do OBJECTS+=("$object"); done < <(
  find "$TARGET/debug/build/lagun" -path '*/out/*' -type f -perm -111 \
    \( -name 'lagun*' -o -name 'integration*' \) 2>/dev/null
)
if [[ "${#OBJECTS[@]}" -eq 0 ]]; then
  echo "error: no instrumented binaries were found" >&2
  exit 1
fi

ARGS=()
for object in "${OBJECTS[@]}"; do ARGS+=(-object "$object"); done
IGNORE='(^|/)(\.cargo|\.rustup|rustc|tests|target)/'
mkdir -p coverage
"$LLVM_BIN/llvm-cov" report "${ARGS[@]}" \
  -instr-profile="$TARGET/combined.profdata" \
  -ignore-filename-regex="$IGNORE" \
  -show-branch-summary | tee coverage/rust-summary.txt
"$LLVM_BIN/llvm-cov" export "${ARGS[@]}" \
  -instr-profile="$TARGET/combined.profdata" \
  -ignore-filename-regex="$IGNORE" \
  -format=lcov > coverage/rust-lcov.info
node "$ROOT/scripts/rust-coverage-summary.mjs" coverage/rust-lcov.info \
  | tee coverage/rust-executable-summary.txt
echo "wrote coverage/rust-summary.txt, coverage/rust-lcov.info, and coverage/rust-executable-summary.txt"
exit "$E2E_STATUS"
