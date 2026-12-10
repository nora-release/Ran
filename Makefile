# Release: `make release` asks which version to release (or skip the question with
# `make release VERSION=patch`, `minor`, `major` or an exact `0.1.0`), then commits,
# tags v<version> and pushes; the tag triggers .github/workflows/release.yml
# (GitHub Releases, PyPI and crates.io).
VERSION ?=

release: check
	@test "$$(git rev-parse --abbrev-ref HEAD)" = main || { echo "release from main"; exit 1; }
	@test -z "$$(git status --porcelain)" || { echo "commit or stash your changes first"; exit 1; }
	git fetch origin main
	@test "$$(git rev-parse HEAD)" = "$$(git rev-parse origin/main)" || { echo "main is not in sync with origin/main"; exit 1; }
	bumpr $(VERSION) --push

check:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings
	cargo test --workspace

.PHONY: release check
