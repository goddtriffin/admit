.PHONY: lint test

lint: ## formats and lints
	cargo fmt --check
	cargo clippy --all-targets --all-features -- -D warnings

test: ## runs the tests
	cargo test --all-features
