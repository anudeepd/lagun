#!/usr/bin/env bash
# Start or stop a temporary MariaDB container for CI integration and E2E tests.
set -euo pipefail

ACTION="${1:-start}"
PORT="${2:-3307}"
CONTAINER_NAME="lagun-mariadb-${PORT}"

start() {
  if docker ps --filter "name=^/${CONTAINER_NAME}$" --format '{{.Names}}' | grep -qx "$CONTAINER_NAME"; then
    echo "MariaDB container already running on port $PORT"
    return
  fi
  docker rm -f "$CONTAINER_NAME" >/dev/null 2>&1 || true
  docker run -d --rm \
    --name "$CONTAINER_NAME" \
    -p "127.0.0.1:${PORT}:3306" \
    -e MARIADB_ROOT_PASSWORD=root \
    mariadb:11 \
    --skip-name-resolve \
    --max-connections=500 >/dev/null

  for _ in $(seq 1 120); do
    if docker exec "$CONTAINER_NAME" mariadb -uroot -proot -e 'SELECT 1' >/dev/null 2>&1; then
      docker exec -i "$CONTAINER_NAME" mariadb -uroot -proot <<'SQL'
CREATE DATABASE IF NOT EXISTS dev;
CREATE DATABASE IF NOT EXISTS e2e_test;
CREATE USER IF NOT EXISTS 'dev'@'%' IDENTIFIED BY 'dev';
CREATE USER IF NOT EXISTS 'dev'@'127.0.0.1' IDENTIFIED BY 'dev';
GRANT ALL PRIVILEGES ON *.* TO 'dev'@'%' WITH GRANT OPTION;
GRANT ALL PRIVILEGES ON *.* TO 'dev'@'127.0.0.1' WITH GRANT OPTION;
FLUSH PRIVILEGES;
SQL
      echo "MariaDB container ready on 127.0.0.1:$PORT (user dev/dev)"
      return
    fi
    sleep 0.5
  done
  echo "MariaDB container failed to start on port $PORT" >&2
  docker logs "$CONTAINER_NAME" | tail -40 >&2 || true
  exit 1
}

stop() {
  docker rm -f "$CONTAINER_NAME" >/dev/null 2>&1 || true
  echo "MariaDB container on port $PORT stopped"
}

case "$ACTION" in
  start) start ;;
  stop) stop ;;
  *) echo "usage: $0 {start|stop} [PORT]" >&2; exit 2 ;;
esac
