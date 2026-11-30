# shellcheck shell=bash
# Shared helpers for the PGO experiment (WI-4957). Sourced, not executed.
set -euo pipefail

PGO_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PGO_OUT="${PGO_OUT:-$PGO_REPO/pgo-out}"          # gitignored
BENCH_DIR="$PGO_REPO/benchnzb"
COMPOSE=(docker compose -f docker-compose.yml -f docker-compose.pgo.yml)

# Toolchain image: the same pinned cross image the release Dockerfile uses, so
# rustc (and the LLVM that llvm-profdata must match) is the release one.
CROSS_IMAGE="${CROSS_IMAGE:-$(sed -n 's/^ARG CROSS_IMAGE=//p' "$PGO_REPO/Dockerfile" | head -1)}"

log() { printf '[pgo] %s\n' "$*" >&2; }
die() { log "error: $*"; exit 1; }

need() { command -v "$1" >/dev/null 2>&1 || die "missing tool: $1"; }

# build_image TAG [extra docker build args...]
# Stage defaults to `runtime`; set PGO_TARGET=runtime-pgo-gen for the
# instrumented (gnu) image.
build_image() {
    local tag=$1; shift
    docker build --target "${PGO_TARGET:-runtime}" -t "$tag" \
        --build-arg "RUSTNZB_BUILD_REF=$(git -C "$PGO_REPO" rev-parse --short HEAD)" \
        "$@" "$PGO_REPO"
}

# Run benchnzb scenarios against RUSTNZB_IMAGE; results land in $1.
run_bench() {
    local results=$1 scenarios=$2
    mkdir -p "$results" "$PGO_OUT"
    export RUSTNZB_IMAGE SCENARIOS="$scenarios"
    (
        cd "$BENCH_DIR"
        "${COMPOSE[@]}" down -v 2>/dev/null || true
        rm -rf state/sabnzbd state/rustnzb
        mkdir -p state/sabnzbd state/rustnzb results
        cp configs/sabnzbd.ini state/sabnzbd/sabnzbd.ini
        cp configs/rustnzb.toml state/rustnzb/config.toml
        # shellcheck disable=SC2012
        # shellcheck disable=SC2012
        before=$(ls results | sort)
        "${COMPOSE[@]}" up --build -d
        code=0
        "${COMPOSE[@]}" wait orchestrator || code=$?
        # Stop rustnzb with its grace period so instrumented builds flush profiles.
        "${COMPOSE[@]}" stop rustnzb || true
        "${COMPOSE[@]}" logs --no-color > "$results/compose.log" 2>&1 || true
        "${COMPOSE[@]}" down -v 2>/dev/null || true
        # shellcheck disable=SC2012
        # shellcheck disable=SC2012
        comm -13 <(printf '%s\n' "$before") <(ls results | sort) \
            | while read -r f; do mv "results/$f" "$results/"; done
        exit "$code"
    )
}
