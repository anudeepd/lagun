.PHONY: build release dev frontend test test-integration fmt clippy e2e licenses mysql-start mysql-stop wheel install-smoke clean

WHEEL_VENV ?= .venv-wheel

build: frontend
	cargo build

release: frontend
	cargo build --release --features ldap

frontend:
	cd frontend && npm run build

dev: frontend
	cargo run -- serve --open

test:
	cargo test
	cargo test --features ldap --lib

test-integration:
	./scripts/dev-mysql.sh start
	cargo test --test integration -- --ignored --test-threads=1

fmt:
	cargo fmt --all

clippy:
	cargo clippy --all-targets -- -D warnings
	cargo clippy --all-targets --features ldap -- -D warnings

licenses:
	node scripts/generate-third-party-licenses.mjs

e2e: release
	./scripts/e2e-mysql.sh start
	cd e2e && E2E_MYSQL_PORT=3308 npx playwright test --reporter=line; status=$$?; cd ..; ./scripts/e2e-mysql.sh stop; exit $$status

# Build the deployable platform wheel. LDAP is compiled in through pyproject.
wheel: frontend $(WHEEL_VENV)/bin/maturin
	$(WHEEL_VENV)/bin/maturin build --release -o dist

$(WHEEL_VENV)/bin/maturin:
	python3 -m venv $(WHEEL_VENV)
	$(WHEEL_VENV)/bin/pip install --disable-pip-version-check "maturin>=1.14,<2"

# Install the wheel in a throwaway venv and exercise the real binary.
install-smoke: wheel
	node scripts/smoke-wheel.mjs dist
	node scripts/smoke-wheel.mjs dist --ldap

mysql-start:
	./scripts/dev-mysql.sh start

mysql-stop:
	./scripts/dev-mysql.sh stop

clean:
	cargo clean
	rm -rf static/assets dist coverage
