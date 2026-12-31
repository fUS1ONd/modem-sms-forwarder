.PHONY: ci
ci:
	cargo fmt --all -- --check
	cargo check --locked --all-targets
	cargo clippy --locked --all-targets -- -D warnings
	cargo nextest run --locked
	cargo machete
	cargo audit
	cargo deny check
