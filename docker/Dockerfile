FROM --platform=$BUILDPLATFORM ubuntu:24.04@sha256:b70dd3c4c01054b2d52f59986b17a9b070612a0a8eee1bc8a8dde885bd120e18 AS builder

# Build arguments for cross-compilation
ARG BUILDPLATFORM
ARG TARGETPLATFORM
ARG TARGETARCH

# Install development tools and dependencies
RUN apt-get update && \
    apt-get install -y \
    build-essential \
    git \
    curl \
    pkg-config \
    protobuf-compiler \
    libprotobuf-dev \
    perl \
    make \
    cmake \
    rustup \
    && rm -rf /var/lib/apt/lists/*

# Install additional tools for cross-compilation if needed
RUN if [ "$TARGETARCH" = "arm64" ] && [ "$BUILDPLATFORM" != "linux/arm64" ]; then \
        apt-get update && \
        apt-get install -y \
        gcc-aarch64-linux-gnu \
        g++-aarch64-linux-gnu && \
        rm -rf /var/lib/apt/lists/*; \
    elif [ "$TARGETARCH" = "amd64" ] && [ "$BUILDPLATFORM" != "linux/amd64" ]; then \
        apt-get update && \
        apt-get install -y \
        gcc-x86-64-linux-gnu \
        g++-x86-64-linux-gnu && \
        rm -rf /var/lib/apt/lists/*; \
    fi

# Set working directory
WORKDIR /app

# Ubuntu's rustup installs the Rust version that this file names
COPY rust-toolchain.toml ./

# Add the appropriate Rust target based on TARGETARCH
RUN if [ "$TARGETARCH" = "arm64" ]; then \
        rustup target add aarch64-unknown-linux-gnu; \
    elif [ "$TARGETARCH" = "amd64" ]; then \
        rustup target add x86_64-unknown-linux-gnu; \
    fi

# Copy workspace root files
COPY Cargo.toml ./
COPY Cargo.lock ./

# Copy proto files (needed by proto crate build script)
COPY proto/ ./proto/

# Copy all crates
COPY crates/ ./crates/

# Copy examples (workspace members referenced by root Cargo.toml)
COPY examples/ ./examples/

# Copy .git so vergen-gitcl can embed the commit hash at build time
COPY .git/ ./.git/

# Build the cloud-agent in release mode for the target architecture
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true
RUN if [ "$TARGETARCH" = "arm64" ]; then \
        export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc && \
        export CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ && \
        export AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar && \
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc && \
        cargo build --locked --release --target aarch64-unknown-linux-gnu -p cli && \
        cp target/aarch64-unknown-linux-gnu/release/cloud-agent /tmp/cloud-agent; \
    elif [ "$TARGETARCH" = "amd64" ]; then \
        export CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc && \
        export CXX_x86_64_unknown_linux_gnu=x86_64-linux-gnu-g++ && \
        export AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar && \
        export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc && \
        cargo build --locked --release --target x86_64-unknown-linux-gnu -p cli && \
        cp target/x86_64-unknown-linux-gnu/release/cloud-agent /tmp/cloud-agent; \
    else \
        cargo build --locked --release -p cli && \
        cp target/release/cloud-agent /tmp/cloud-agent; \
    fi

# Create output directory and copy binary
RUN mkdir -p /output && cp /tmp/cloud-agent /output/

# List the output
RUN ls -lh /output/ && echo "Binary built successfully for $TARGETARCH"

# The binary will be at /output/cloud-agent
# This can be extracted using docker cp when the container is created
