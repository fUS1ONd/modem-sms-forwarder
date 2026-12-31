.PHONY: ci
ci:
	cargo fmt --all -- --check
	cargo check --all-targets
	cargo clippy --all-targets -- -D warnings
	cargo nextest run
	cargo machete
	cargo audit
	cargo deny check
