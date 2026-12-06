.PHONY: build release dev frontend test test-integration fmt clippy e2e licenses mysql-start mysql-stop clean

build: frontend
	cargo build

release: frontend
	cargo build --release

frontend:
	cd frontend && npm run build

dev: frontend
	cargo run -- serve --open

test:
	cargo test

test-integration:
	./scripts/dev-mysql.sh start
	cargo test --test integration -- --ignored --test-threads=1

fmt:
	cargo fmt --all

clippy:
	cargo clippy --all-targets -- -D warnings

licenses:
	python3 scripts/generate-third-party-licenses.py

e2e: release
	./scripts/e2e-mysql.sh start
	cd e2e && E2E_MYSQL_PORT=3308 npx playwright test --reporter=line; status=$$?; cd ..; ./scripts/e2e-mysql.sh stop; exit $$status

mysql-start:
	./scripts/dev-mysql.sh start

mysql-stop:
	./scripts/dev-mysql.sh stop

clean:
	cargo clean
	rm -rf static/assets
