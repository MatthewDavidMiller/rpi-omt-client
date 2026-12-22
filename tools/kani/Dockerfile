# Kani Rust Verifier companion image (glibc).
#
# Kani 0.68.0 ships official pre-built binaries and a pinned nightly compiler
# for x86_64-unknown-linux-gnu (glibc) only; its CBMC binary requires glibc
# symbols (__wmemcpy_chk, closefrom) that Alpine's gcompat does not provide.
# Keeping Kani in this digest-pinned Debian companion image leaves the main
# Alpine/musl toolbox (tools/toolbox/Dockerfile) untouched so shipped-binary
# builds and ABI probes stay aligned with Alpine 3.23.8.

ARG DEBIAN_DIGEST=sha256:89752e4ca018819124905ecbc6990f385c0e2aab3b7cf7ccb104d7ad3fc5ab5b

# hadolint ignore=DL3006
FROM docker.io/library/debian:bookworm-slim@${DEBIAN_DIGEST}

SHELL ["/bin/bash", "-eo", "pipefail", "-c"]

# Base image is digest-pinned; apt security updates track bookworm-slim.
# hadolint ignore=DL3008
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        curl \
        git \
        libasound2-dev \
        libssl-dev \
        pkg-config \
        tar \
    && rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/opt/rustup
ENV CARGO_HOME=/opt/cargo
ENV KANI_HOME=/opt/kani
ENV PATH="/opt/cargo/bin:${PATH}"

ARG RUSTUP_VERSION=1.29.1
ARG RUST_STABLE=1.98.1
ARG KANI_VERSION=0.68.0
ARG KANI_X86_64_SHA256=32e2b484d73ede0bbf64a2cf0879c4259422497d8aec4ee67d448de9ae7843d3

# Install pinned rustup + stable toolchain and the pinned Kani 0.68.0 bundle.
RUN download_dir="$(mktemp -d)" \
    && curl -fsSLo "${download_dir}/rustup-init" \
        "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/x86_64-unknown-linux-gnu/rustup-init" \
    && chmod 0755 "${download_dir}/rustup-init" \
    && "${download_dir}/rustup-init" -y --no-modify-path --profile minimal \
        --default-host x86_64-unknown-linux-gnu \
        --default-toolchain "${RUST_STABLE}" \
    && mkdir -p "${KANI_HOME}" \
    && curl -fsSLo "${download_dir}/kani.tar.gz" \
        "https://github.com/model-checking/kani/releases/download/kani-${KANI_VERSION}/kani-${KANI_VERSION}-x86_64-unknown-linux-gnu.tar.gz" \
    && printf '%s  %s\n' "${KANI_X86_64_SHA256}" "${download_dir}/kani.tar.gz" | sha256sum -c - \
    && tar -xzf "${download_dir}/kani.tar.gz" -C "${KANI_HOME}" \
    && ln -s "${KANI_HOME}/kani-${KANI_VERSION}/bin/kani-driver" /usr/local/bin/kani \
    && ln -s "${KANI_HOME}/kani-${KANI_VERSION}/bin/kani-driver" /usr/local/bin/cargo-kani \
    && ln -s "${KANI_HOME}/kani-${KANI_VERSION}/bin/cbmc" /usr/local/bin/cbmc \
    && ln -s "${KANI_HOME}/kani-${KANI_VERSION}/bin/kissat" /usr/local/bin/kissat \
    && KANI_TOOLCHAIN="$(cat "${KANI_HOME}/kani-${KANI_VERSION}/rust-toolchain-version")" \
    && rustup toolchain install "${KANI_TOOLCHAIN}" --profile minimal --component rust-src \
    && rm -rf "${download_dir}" \
    && chmod -R a+rX "${RUSTUP_HOME}" "${CARGO_HOME}" "${KANI_HOME}"

ENV LD_LIBRARY_PATH="/opt/rustup/toolchains/nightly-2026-08-21-x86_64-unknown-linux-gnu/lib"
ENV PATH="/opt/kani/kani-0.68.0/bin:${PATH}"
RUN mkdir -p /kani-home && chmod 1777 /kani-home \
    && git config --system --add safe.directory '*'

WORKDIR /work
