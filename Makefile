# help, check, check-fast, kit-check, update, allow and others; it also refuses make -i, with which a refused release would exit 0.
include ci/kit.mk

.PHONY: check-precision check-proto oracle replay build-arm build-x86 build-mac build-all bump release-check release delete

# One target at a time, also under make -j: the builds share a container name and the release steps run in order.
.NOTPARALLEL:

PRECISION_DIRS := crates/agent-logic/src crates/cloud-agent/src crates/cli/src crates/atomic-quote/src crates/tx-verifier/src crates/message-signing/src crates/orderbook-proto/src crates/agent-store/src crates/local-operational-signer/src
PRECISION_ALLOW := lint/precision-allow.txt

# CI runs these two as well: [local] check in ci/repo.toml.
check-precision: ## Refuse a {:.N} format of a number that lint/precision-allow.txt does not name
	@test -r $(PRECISION_ALLOW) || { echo "$(PRECISION_ALLOW) is missing" >&2; exit 1; }
	@hits=$$(grep -rE '\{[A-Za-z_0-9]*:[^{}]*\.([3-9]|[1-9][0-9]|\*|[A-Za-z_0-9]+\$$)[xX]?\??\}' $(PRECISION_DIRS)) || [ $$? -eq 1 ] || exit 2; \
	tmp=$$(mktemp) || exit 2; trap 'rm -f "$$tmp"' EXIT; \
	LC_ALL=C sort $(PRECISION_ALLOW) > "$$tmp" || exit 2; \
	new=$$(printf '%s\n' "$$hits" | grep -v '^$$' | LC_ALL=C sort | LC_ALL=C comm -23 - "$$tmp"); \
	if [ -n "$$new" ]; then printf 'Unreviewed {:.N} formatting; use num::Dp on Decimal:\n%s\n' "$$new" >&2; exit 1; fi

check-proto: ## Compile every .proto file, also those that no build script names
	find proto -name '*.proto' -exec protoc --proto_path=proto --descriptor_set_out=/dev/null {} +
	find crates/tx-verifier/proto -name '*.proto' -exec protoc --proto_path=crates/tx-verifier/proto --descriptor_set_out=/dev/null {} +

# The hash oracle is a workspace of its own (tools/hash-oracle, with its own Cargo.lock, built under target/hash-oracle),
# so canton-ledger from crates.io never enters this workspace's lockfile.
oracle: ## Compare the agent's transaction hasher with canton-ledger's on Canton's vectors, the captured fixtures and generated transactions
	cargo test --locked --manifest-path tools/hash-oracle/Cargo.toml --target-dir target/hash-oracle

# The transaction replay is a workspace of its own as well (tools/tx-replay, built under target/tx-replay). CAPTURE names
# capture files or directories; ARGS passes its other options (--format, --network, --json FILE, --summary FILE).
replay: ## Replay captured transactions through the agent's verifier, all checks enforced and in the default mode, and print a table per operation type: make replay CAPTURE=<dir or files> [ARGS="--network mainnet --json out.jsonl"]
	@test -n "$(CAPTURE)" || { echo 'Usage: make replay CAPTURE=<capture dir or files> [ARGS="--format ... --network ... --json FILE --summary FILE"]' >&2; exit 2; }
	cargo run --locked --release --manifest-path tools/tx-replay/Cargo.toml --target-dir target/tx-replay -- $(ARGS) $(CAPTURE)

# Each build of a maintainer prints the crate versions allowed although fresh or vulnerable. Nobody else has the private CI kit, or needs it to build.
PRINT_ALLOWED := sh ci/kit.sh tool crates.py list --quiet ci/allowed-crates.toml 2>/dev/null || true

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

# make release-check, then make release: scripts/release.sh, next to this
# Makefile, checks and pushes v<Cargo.toml version>; .github/workflows/release.yml publishes it.
RELEASE_SH := scripts/release.sh
# The commit that is checked, built, tagged and published: HEAD when make starts.
RELEASE_COMMIT := $(shell git rev-parse --verify -q HEAD 2>/dev/null)

bump: ## Bump version in Cargo.toml and Cargo.lock (next patch after confirmation, or VERSION=X.Y.Z)
	@sh scripts/bump-version.sh "$(if $(filter command,$(origin VERSION)),$(VERSION))" "$(origin VERSION)"

release-check: ## Run every release check for the version in Cargo.toml, make check included; asks for Touch ID at the start; tags and publishes nothing
	@sh "$(RELEASE_SH)" check "$(RELEASE_COMMIT)" "$(origin VERSION)"

release: ## Check (make check only when it has not passed on this commit in the last 24 hours), wait for a key, sign the tag of HEAD and push v<version in Cargo.toml>; CI builds the archives and publishes the GitHub release
	@sh "$(RELEASE_SH)" publish "$(RELEASE_COMMIT)" "$(origin VERSION)"

delete: ## Delete tag v<version in Cargo.toml> on origin and locally once you type it, when GitHub has not published its release and no release run is unfinished
	@sh "$(RELEASE_SH)" delete "$(RELEASE_COMMIT)" "$(origin VERSION)"
