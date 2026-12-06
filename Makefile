.PHONY: help lint build-arm build-x86 build-mac build-all release-archives release-check release

.DEFAULT_GOAL := help

# One target at a time, also under make -j: the builds share a container name and the release steps run in order.
.NOTPARALLEL:

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-20s %s\n", $$1, $$2}'

LINT_PACKAGES := -p agent-logic -p cloud-agent -p cli -p tx-verifier -p message-signing -p atomic-quote -p orderbook-proto

PRECISION_DIRS := crates/agent-logic/src crates/cloud-agent/src crates/cli/src crates/atomic-quote/src crates/tx-verifier/src crates/message-signing/src crates/orderbook-proto/src
PRECISION_ALLOW := lint/precision-allow.txt

lint: ## Run clippy with the no-panic gates (deny attributes plus clippy.toml) and the precision grep gate
	cargo clippy $(LINT_PACKAGES) --lib --bins
	@test -r $(PRECISION_ALLOW) || { echo "$(PRECISION_ALLOW) is missing" >&2; exit 1; }
	@hits=$$(grep -rE '\{[A-Za-z_0-9]*:[^{}]*\.([3-9]|[1-9][0-9]|\*|[A-Za-z_0-9]+\$$)[xX]?\??\}' $(PRECISION_DIRS)) || [ $$? -eq 1 ] || exit 2; \
	tmp=$$(mktemp) || exit 2; trap 'rm -f "$$tmp"' EXIT; \
	LC_ALL=C sort $(PRECISION_ALLOW) > "$$tmp" || exit 2; \
	new=$$(printf '%s\n' "$$hits" | grep -v '^$$' | LC_ALL=C sort | LC_ALL=C comm -23 - "$$tmp"); \
	if [ -n "$$new" ]; then printf 'Unreviewed {:.N} formatting; use num::Dp on Decimal:\n%s\n' "$$new" >&2; exit 1; fi

build-arm: ## Build cloud-agent for Ubuntu Linux ARM64 (aarch64) using Docker
	@echo "Building cloud-agent for Ubuntu Linux ARM64..."
	@mkdir -p docker/release/arm
	@DOCKER_BUILDKIT=1 docker build \
		--platform linux/arm64 \
		-f docker/Dockerfile \
		-t cloud-agent-builder:arm64 \
		--progress=plain \
		.
	@echo "Extracting binary from Docker image..."
	@docker create --name cloud-agent-extract cloud-agent-builder:arm64
	@docker cp cloud-agent-extract:/output/cloud-agent docker/release/arm/cloud-agent
	@docker rm cloud-agent-extract
	@docker rmi cloud-agent-builder:arm64 2>/dev/null || true
	@echo "cloud-agent built successfully for ARM64"
	@echo "Binary location: docker/release/arm/cloud-agent"

build-x86: ## Build cloud-agent for Ubuntu Linux x86_64 (amd64) using Docker
	@echo "Building cloud-agent for Ubuntu Linux x86_64..."
	@mkdir -p docker/release/x86
	@DOCKER_BUILDKIT=1 docker build \
		--platform linux/amd64 \
		-f docker/Dockerfile \
		-t cloud-agent-builder:amd64 \
		--progress=plain \
		.
	@echo "Extracting binary from Docker image..."
	@docker create --name cloud-agent-extract cloud-agent-builder:amd64
	@docker cp cloud-agent-extract:/output/cloud-agent docker/release/x86/cloud-agent
	@docker rm cloud-agent-extract
	@docker rmi cloud-agent-builder:amd64 2>/dev/null || true
	@echo "cloud-agent built successfully for x86_64"
	@echo "Binary location: docker/release/x86/cloud-agent"

# build-mac removes target/release/cloud-agent before the build, so it never copies an older binary:
# with build.target or CARGO_BUILD_TARGET set, cargo writes target/<target>/release/cloud-agent instead.
build-mac: ## Build cloud-agent for macOS Apple Silicon (M1/M2/M3) natively
	@echo "Building cloud-agent for macOS Apple Silicon..."
	@mkdir -p docker/release/mac
	@rm -f target/release/cloud-agent
	@CARGO_TARGET_DIR=target cargo build --locked --release --bin cloud-agent
	@test -f target/release/cloud-agent || { echo "Failed: cargo build did not write target/release/cloud-agent; build.target (in a .cargo/config.toml) or CARGO_BUILD_TARGET sends it to target/<target>/release. Remove that setting (unset CARGO_BUILD_TARGET), then run make again." >&2; exit 1; }
	@cp target/release/cloud-agent docker/release/mac/cloud-agent
	@echo "cloud-agent built successfully for macOS Apple Silicon"
	@echo "Binary location: docker/release/mac/cloud-agent"

build-all: build-arm build-x86 build-mac ## Build cloud-agent for all platforms (Linux ARM64, x86_64, macOS Silicon)
	@echo "Built cloud-agent for all platforms"

release-archives: build-all ## Build and create release archives for all platforms
	@echo "Creating release archives..."
	@mkdir -p docker/release/github
	@echo "Creating ARM64 Linux archive..."
	@cd docker/release/arm && COPYFILE_DISABLE=1 tar --no-xattrs -czf ../github/cloud-agent-arm64-linux.tar.gz cloud-agent
	@echo "Creating x86_64 Linux archive..."
	@cd docker/release/x86 && COPYFILE_DISABLE=1 tar --no-xattrs -czf ../github/cloud-agent-x86_64-linux.tar.gz cloud-agent
	@echo "Creating macOS Apple Silicon archive..."
	@cd docker/release/mac && COPYFILE_DISABLE=1 tar --no-xattrs -czf ../github/cloud-agent-macos-silicon.tar.gz cloud-agent
	@cp install.sh docker/release/github/install.sh && chmod 755 docker/release/github/install.sh
	@echo "Calculating checksums..."
	@cd docker/release/github && shasum -a 256 *.tar.gz install.sh > checksums.txt
	@echo "Release archives created:"
	@ls -lh docker/release/github/

# Usage: make release-check, then make release (SIGN=1 signs the tag with git tag -s). The version
# is [workspace.package] version in Cargo.toml; VERSION= on the command line is refused. The checks,
# the tag and the GitHub release are in scripts/release.sh, next to this Makefile (so
# make -f path/to/Makefile works too).
RELEASE_MAKEFILE := $(lastword $(MAKEFILE_LIST))
RELEASE_SH := $(dir $(RELEASE_MAKEFILE))scripts/release.sh
# The commit that is checked, built, tagged and published: HEAD when make starts.
RELEASE_COMMIT := $(shell git rev-parse --verify -q HEAD 2>/dev/null)

# make -i (--ignore-errors, also MAKEFLAGS=i) would run the publish line after a failed check or build,
# with archives left from an earlier build, so make release refuses it before anything runs.
ifneq ($(filter release,$(MAKECMDGOALS)),)
ifneq ($(findstring i,$(filter-out --%,$(firstword -$(MAKEFLAGS)))),)
$(error Refused: make release cannot run with -i (--ignore-errors), because a failed check or build would then not stop it from publishing. Run it without -i: make release)
endif
endif

release-check: ## Run every release check for the version in Cargo.toml; tags and publishes nothing
	@sh "$(RELEASE_SH)" check "$(RELEASE_COMMIT)" "$(origin VERSION)" "$(SIGN)"

# Three separate lines: make -n runs only the $(MAKE) line (itself as make -n), so it never publishes.
release: ## Check, build the archives, tag HEAD and publish Cloud Agent v<version in Cargo.toml> on GitHub (SIGN=1 signs the tag)
	@sh "$(RELEASE_SH)" check "$(RELEASE_COMMIT)" "$(origin VERSION)" "$(SIGN)"
	@$(MAKE) --no-print-directory -f "$(RELEASE_MAKEFILE)" release-archives
	@sh "$(RELEASE_SH)" publish "$(RELEASE_COMMIT)" "$(origin VERSION)" "$(SIGN)"
