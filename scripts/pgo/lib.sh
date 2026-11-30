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

# Orchestrator log lines that mean the rustnzb side is not doing real work
# (e.g. `[rustnzb] Failed to add NZB: ... 401 Unauthorized`). The orchestrator
# itself carries on to the next client/scenario after these, so run_bench
# watches for them and stops the stack when PGO_FAILFAST=1.
RNZB_FAIL_RE='\[rustnzb\] +Failed to|Fatal error|auth setup'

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
        watchdog=
        if [ "${PGO_FAILFAST:-}" = 1 ]; then
            (
                while sleep 10; do
                    if "${COMPOSE[@]}" logs --no-color orchestrator 2>/dev/null \
                        | grep -Eq "$RNZB_FAIL_RE"; then
                        touch "$results/.failfast"
                        "${COMPOSE[@]}" kill orchestrator || true
                        exit 0
                    fi
                done
            ) &
            watchdog=$!
        fi
        code=0
        "${COMPOSE[@]}" wait orchestrator || code=$?
        [ -z "$watchdog" ] || kill "$watchdog" 2>/dev/null || true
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

# check_results DIR: fail unless every benchnzb result in DIR shows rustnzb
# finished (outcome Succeeded) and the compose log has no rustnzb errors.
# Needs jq. A 401 on /api/queue/add shows up as SubmissionFailed.
check_results() {
    local dir=$1 f n=0 bad=0
    need jq
    [ ! -e "$dir/.failfast" ] || { log "stopped early: rustnzb step failed (see $dir/compose.log)"; bad=1; }
    while IFS= read -r f; do
        n=$((n + 1))
        jq -r '.[] | "\(.scenario // .rustnzb.scenario)\t\(.rustnzb.outcome // "missing")"' "$f" \
            | while IFS=$'\t' read -r scenario outcome; do
                [ "$outcome" = Succeeded ] || printf '[pgo] scenario %s: rustnzb outcome %s\n' "$scenario" "$outcome" >&2
            done
        if jq -e 'any(.[]; (.rustnzb.outcome // "missing") != "Succeeded")' "$f" >/dev/null; then bad=1; fi
    done < <(find "$dir" -name 'benchmark_*.json')
    [ "$n" -gt 0 ] || { log "no benchmark_*.json under $dir: no scenario completed"; bad=1; }
    if [ -f "$dir/compose.log" ] && grep -Eq '(Failed to add NZB|\[rustnzb\] +Failed to)' "$dir/compose.log"; then
        log "compose.log shows rustnzb errors:"
        grep -E 'Failed to add NZB|\[rustnzb\] +Failed to' "$dir/compose.log" | head -5 >&2
        bad=1
    fi
    [ "$bad" -eq 0 ] || die "workload did not run cleanly against rustnzb; refusing to produce a profile"
}
