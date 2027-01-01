.PHONY: ci changelog verify-changelog
ci:
	cargo fmt --all -- --check
	cargo check --locked --all-targets
	cargo clippy --locked --all-targets -- -D warnings
	cargo nextest run --locked
	cargo machete
	cargo audit
	cargo deny check
	$(MAKE) verify-changelog

changelog:
	python3 scripts/generate-changelog.py --output CHANGELOG.md

verify-changelog:
	python3 scripts/verify-changelog.py
	python3 scripts/test_changelog_edge_cases.py
