.PHONY: ci changelog check-changelog changelog-section verify-changelog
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

check-changelog:
	python3 scripts/generate-changelog.py --check --output CHANGELOG.md

changelog-section:
	@test -n "$(VERSION)" || (echo "Укажите версию: make changelog-section VERSION=vX.Y.Z" >&2; exit 2)
	@python3 scripts/generate-changelog.py --section "$(VERSION)"

verify-changelog:
	$(MAKE) check-changelog
	python3 scripts/verify-changelog.py
	python3 scripts/test_changelog_edge_cases.py
	python3 scripts/test_changelog_v2_edge_cases.py
