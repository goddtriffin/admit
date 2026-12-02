ifndef ADMIT
ADMIT := $(shell command -v admit >/dev/null 2>&1 && echo admit)
endif
export ADMIT

.PHONY: lint test

lint: ## formats and lints
	cargo fmt --check
	$(ADMIT) cargo clippy --all-targets --all-features -- -D warnings

test: ## runs the tests
	$(ADMIT) cargo test --all-features
