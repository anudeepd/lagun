#!/usr/bin/env bash
# Private MariaDB for the Playwright suite. Kept separate from the development
# instance so the e2e sidebar sees only the schema it creates itself.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BASE="${LAGUN_MYSQL_BASE:-$ROOT}"
DATA="$BASE/.dev/e2e-mysql/data"
RUN="$BASE/.dev/e2e-mysql/run"
LOG="$BASE/.dev/e2e-mysql/server.log"
PORT="${E2E_MYSQL_PORT:-3308}"
SOCKET="$RUN/mysql.sock"
PIDFILE="$RUN/mysql.pid"
SERVER="$(command -v mariadbd || command -v mysqld || true)"
CLIENT="$(command -v mariadb || command -v mysql || true)"

start() {
  if [[ "${LAGUN_SKIP_LOCAL_MYSQL:-}" == "1" ]]; then
    echo "Skipping local e2e MariaDB startup (LAGUN_SKIP_LOCAL_MYSQL=1)"
    return
  fi
  if [[ -z "$SERVER" || -z "$CLIENT" ]]; then
    echo "error: mariadbd/mariadb binaries not found in PATH" >&2
    exit 1
  fi
  if [[ -f "$PIDFILE" ]] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
    echo "e2e MariaDB already running on port $PORT"
    return
  fi
  if [[ ! -d "$DATA/mysql" ]]; then
    mkdir -p "$DATA" "$RUN"
    INSTALL="$(command -v mariadb-install-db || command -v mysql_install_db)"
    if [[ "${CI:-}" == "true" ]]; then
      # GitHub runners are not root, but the Debian installer wants to chown
      # the packaged plugin directory. Initialize as root, then hand the data
      # directory to the runner that will own the server process.
      sudo chown -R mysql:mysql "$BASE/.dev"
      sudo "$INSTALL" --no-defaults --user=mysql --datadir="$DATA" \
        --auth-root-authentication-method=normal --skip-test-db >/dev/null
      sudo chown -R "$(id -u):$(id -g)" "$BASE/.dev"
    else
      "$INSTALL" --no-defaults --user="$(id -un)" --datadir="$DATA" \
        --auth-root-authentication-method=normal --skip-test-db >/dev/null
    fi
  fi
  mkdir -p "$RUN"
  echo "private MariaDB user: $(id -un) $(id -u):$(id -g)"
  ls -ld "$ROOT" "$BASE/.dev" "$ROOT/.dev/mysql" "$DATA" || true
  "$SERVER" --no-defaults --datadir="$DATA" --port="$PORT" \
    --bind-address=127.0.0.1 --socket="$SOCKET" --pid-file="$PIDFILE" \
    --log-error="$LOG" --skip-name-resolve --max-connections=500 >/dev/null 2>&1 &
  for _ in $(seq 1 100); do
    if "$CLIENT" --protocol=socket --socket="$SOCKET" -uroot -e 'SELECT 1' >/dev/null 2>&1; then
      "$CLIENT" --protocol=socket --socket="$SOCKET" -uroot <<'SQL'
CREATE DATABASE IF NOT EXISTS e2e_test;
CREATE USER IF NOT EXISTS 'dev'@'127.0.0.1' IDENTIFIED BY 'dev';
GRANT ALL PRIVILEGES ON *.* TO 'dev'@'127.0.0.1';
FLUSH PRIVILEGES;
SQL
      echo "e2e MariaDB ready on 127.0.0.1:$PORT"
      return
    fi
    sleep 0.2
  done
  echo "e2e MariaDB failed to start; log follows:" >&2
  tail -40 "$LOG" >&2
  exit 1
}

stop() {
  if [[ "${LAGUN_SKIP_LOCAL_MYSQL:-}" == "1" ]]; then
    return
  fi
  if [[ -f "$PIDFILE" ]]; then
    pid="$(cat "$PIDFILE" 2>/dev/null || true)"
    if [[ -n "$pid" ]]; then
      kill "$pid" 2>/dev/null || true
      for _ in $(seq 1 50); do
        kill -0 "$pid" 2>/dev/null || { echo "e2e MariaDB stopped"; return; }
        sleep 0.1
      done
    fi
  fi
  echo "e2e MariaDB not running"
}

case "${1:-start}" in
  start) start ;;
  stop) stop ;;
  *) echo "usage: $0 {start|stop}" >&2; exit 2 ;;
esac
