.PHONY: help lint oracle replay build-arm build-x86 build-mac build-all update allow keys bump release-check release delete

.DEFAULT_GOAL := help

# One target at a time, also under make -j: the builds share a container name and the release steps run in order.
.NOTPARALLEL:

help: ## Show this help
	@grep -E '^[a-zA-Z0-9_-]+:.*?## .*$$' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-20s %s\n", $$1, $$2}'

LINT_PACKAGES := -p agent-control -p agent-controller -p agent-logic -p cloud-agent -p cli -p tx-verifier -p message-signing -p atomic-quote -p orderbook-proto -p local-operational-signer

PRECISION_DIRS := crates/agent-logic/src crates/cloud-agent/src crates/cli/src crates/atomic-quote/src crates/tx-verifier/src crates/message-signing/src crates/orderbook-proto/src crates/agent-store/src crates/local-operational-signer/src
PRECISION_ALLOW := lint/precision-allow.txt

lint: ## Run clippy with the no-panic gates (deny attributes plus clippy.toml) and the precision grep gate
	cargo clippy $(LINT_PACKAGES) --lib --bins
	cargo clippy -p agent-store --all-features --lib
	@test -r $(PRECISION_ALLOW) || { echo "$(PRECISION_ALLOW) is missing" >&2; exit 1; }
	@hits=$$(grep -rE '\{[A-Za-z_0-9]*:[^{}]*\.([3-9]|[1-9][0-9]|\*|[A-Za-z_0-9]+\$$)[xX]?\??\}' $(PRECISION_DIRS)) || [ $$? -eq 1 ] || exit 2; \
	tmp=$$(mktemp) || exit 2; trap 'rm -f "$$tmp"' EXIT; \
	LC_ALL=C sort $(PRECISION_ALLOW) > "$$tmp" || exit 2; \
	new=$$(printf '%s\n' "$$hits" | grep -v '^$$' | LC_ALL=C sort | LC_ALL=C comm -23 - "$$tmp"); \
	if [ -n "$$new" ]; then printf 'Unreviewed {:.N} formatting; use num::Dp on Decimal:\n%s\n' "$$new" >&2; exit 1; fi

# The hash oracle is a workspace of its own (tools/hash-oracle, with its own Cargo.lock, built under target/hash-oracle),
# so canton-ledger from crates.io never enters this workspace's lockfile.
oracle: ## Compare the agent's transaction hasher with canton-ledger's on Canton's vectors, the captured fixtures and generated transactions
	cargo test --locked --manifest-path tools/hash-oracle/Cargo.toml --target-dir target/hash-oracle

# The transaction replay is a workspace of its own as well (tools/tx-replay, built under target/tx-replay). CAPTURE names
# capture files or directories; ARGS passes its other options (--format, --network, --json FILE, --summary FILE).
replay: ## Replay captured transactions through the agent's verifier, all checks enforced and in the default mode, and print a table per operation type: make replay CAPTURE=<dir or files> [ARGS="--network mainnet --json out.jsonl"]
	@test -n "$(CAPTURE)" || { echo 'Usage: make replay CAPTURE=<capture dir or files> [ARGS="--format ... --network ... --json FILE --summary FILE"]' >&2; exit 2; }
	cargo run --locked --release --manifest-path tools/tx-replay/Cargo.toml --target-dir target/tx-replay -- $(ARGS) $(CAPTURE)

# Each build prints the crate versions allowed although fresh or vulnerable; without python3 3.11 it only says so.
ALLOWED_CRATES := scripts/ci/allowed-crates.toml
PRINT_ALLOWED := python3 -I scripts/ci/crates.py list --quiet $(ALLOWED_CRATES) || true

update: ## Update every crate in Cargo.lock to its newest compatible version that is at least 7 days old; security fixes at once
	@python3 -I scripts/ci/crates.py update --edit-policies $(ALLOWED_CRATES) deny.toml:Cargo.toml

allow: ## Print the crates allowed although fresh or vulnerable, or allow one: make allow FRESH=name@1.2.3 REASON="why" (or VULNERABLE=name@1.2.3)
	@python3 -I scripts/ci/crates.py allow --fresh "$$FRESH" --vulnerable "$$VULNERABLE" --reason "$$REASON" --edit-policies $(ALLOWED_CRATES) deny.toml:Cargo.toml

keys: ## Self-test the key scan, then list the fixed keys in what git would add that scripts/ci/keys-allowed.toml does not allow (report only; scripts/ci/keys.py --history counts them in every commit)
	@python3 -I scripts/ci/keys.py --self-test
	@python3 -I scripts/ci/keys.py

build-arm: ## Build cloud-agent for Ubuntu Linux ARM64 (aarch64) using Docker
	@$(PRINT_ALLOWED)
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
	@$(PRINT_ALLOWED)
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
	@$(PRINT_ALLOWED)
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

# make release-check, then make release (SIGN=1 signs the tag): scripts/release.sh, next to this
# Makefile, checks and pushes v<Cargo.toml version>; .github/workflows/release.yml publishes it.
RELEASE_MAKEFILE := $(lastword $(MAKEFILE_LIST))
RELEASE_SH := $(dir $(RELEASE_MAKEFILE))scripts/release.sh
# The commit that is checked, built, tagged and published: HEAD when make starts.
RELEASE_COMMIT := $(shell git rev-parse --verify -q HEAD 2>/dev/null)

# With make -i (--ignore-errors, also MAKEFLAGS=i) a refused or failed release would still exit 0,
# so make release refuses it before anything runs.
ifneq ($(filter release,$(MAKECMDGOALS)),)
ifneq ($(findstring i,$(filter-out --% %=% -C% -E% -f% -I% -j% -l% -o% -O% -W%,$(firstword -$(MAKEFLAGS)) $(filter -%,$(MAKEFLAGS)))),)
$(error Refused: make release cannot run with -i (--ignore-errors), because make would then exit 0 even when the release is refused or fails. Run it without -i: make release)
endif
endif

bump: ## Bump version in Cargo.toml and Cargo.lock (next patch after confirmation, or VERSION=X.Y.Z)
	@sh "$(dir $(RELEASE_MAKEFILE))scripts/bump-version.sh" "$(if $(filter command,$(origin VERSION)),$(VERSION))" "$(origin VERSION)"

release-check: ## Run every release check for the version in Cargo.toml, the CI test job's clippy gate and workspace tests and the deny job's crate checks included; tags and publishes nothing
	@sh "$(RELEASE_SH)" check "$(RELEASE_COMMIT)" "$(origin VERSION)" "$(SIGN)"

release: ## Check (CI test and deny job gates included), tag HEAD and push v<version in Cargo.toml>; CI builds the archives and publishes the GitHub release (SIGN=1 signs the tag)
	@sh "$(RELEASE_SH)" publish "$(RELEASE_COMMIT)" "$(origin VERSION)" "$(SIGN)"

delete: ## Delete tag v<version in Cargo.toml> on origin and locally once you type it, when GitHub has not published its release and no release run is unfinished
	@sh "$(RELEASE_SH)" delete "$(RELEASE_COMMIT)" "$(origin VERSION)"
