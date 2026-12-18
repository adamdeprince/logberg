.PHONY: frontend check release search-model ocr-browser-models

frontend:
	npm ci
	npm run build

check: frontend
	npm test
	cargo fmt --all --check
	cargo test --workspace --locked

release: check
	pkg-config --atleast-version=3.54.0 sqlite3
	LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo build --workspace --release --locked

search-model:
	sh scripts/fetch-search-model.sh

ocr-browser-models:
	sh scripts/fetch-browser-ocr-models.sh
