.PHONY: ci changelog check-changelog changelog-section verify-changelog verify-release
ci:
	cargo fmt --all -- --check
	cargo check --locked --all-targets
	cargo clippy --locked --all-targets -- -D warnings
	cargo nextest run --locked
	cargo machete
	cargo audit
	cargo deny check
	$(MAKE) verify-changelog
	$(MAKE) verify-release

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

verify-release:
	python3 scripts/test_verify_release_tag.py
	python3 scripts/test_verify_release_tag_edge_cases.py
	python3 scripts/test_build_release_archives.py
	python3 scripts/test_build_release_archives_edge_cases.py
	python3 scripts/test_publish_release.py
	python3 scripts/test_publish_release_edge_cases.py
