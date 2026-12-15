.PHONY: build frontend release

build: frontend
	cargo build --workspace --locked

frontend:
	npm ci
	npm run build

release: frontend
	pkg-config --atleast-version=3.54.0 sqlite3
	LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo build --workspace --release --locked
