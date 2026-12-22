#!/bin/bash
# Run Kani Rust Verifier inside the glibc companion image (tools/kani/Dockerfile).
#
# Usage: ./scripts/kani.sh <command> [args...]
#        ./scripts/kani.sh --build          Build (or rebuild) the image only
#
# Examples:
#   ./scripts/kani.sh kani --version
#   ./scripts/kani.sh kani /path/to/file.rs
#   ./scripts/kani.sh cargo kani -p omt-receiver-core

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
# shellcheck source=scripts/docker-test-env.sh
source "${SCRIPT_DIR}/docker-test-env.sh"

DOCKERFILE="${PROJECT_ROOT}/tools/kani/Dockerfile"
KANI_REPO=omt-kani

kani_tag() {
    local digest
    digest="$(sha256sum "${DOCKERFILE}" | cut -c1-16)"
    printf '%s:%s\n' "${KANI_REPO}" "${digest}"
}

build_kani() {
    local tag="$1"
    echo "=== Building Kani image ${tag} ===" >&2
    container_engine_build \
        --platform linux/amd64 \
        -f "${DOCKERFILE}" \
        -t "${tag}" \
        "${PROJECT_ROOT}"
}

ensure_test_container_engine
tag="$(kani_tag)"

if [[ "${1:-}" == "--build" ]]; then
    build_kani "${tag}"
    exit 0
fi

if ! "${CONTAINER_ENGINE}" image inspect "${tag}" >/dev/null 2>&1; then
    build_kani "${tag}"
fi

[[ $# -gt 0 ]] || { echo "Usage: $0 <command> [args...]" >&2; exit 2; }

user_args=()
if [[ "$(basename "${CONTAINER_ENGINE}")" == "podman" ]]; then
    user_args=(--userns=keep-id)
else
    uid="$(id -u)"
    gid="$(id -g)"
    user_args=(--user "${uid}:${gid}")
fi

exec "${CONTAINER_ENGINE}" run --rm \
    "${user_args[@]}" \
    -e HOME=/kani-home \
    -v "${PROJECT_ROOT}:${PROJECT_ROOT}" \
    -w "${PWD}" \
    "${tag}" \
    "$@"
