#!/usr/bin/env bash
# Benchmark default vs PGO release images (WI-4957, GH #328). Opt-in; not CI.
#
# Builds both images (timing the builds), records binary size, then runs the
# benchnzb scenarios RUNS times per image, interleaved, and prints a summary
# table (rustnzb throughput and CPU) as Markdown for PERFORMANCE_STATUS.md.
#
# Usage: scripts/pgo/compare.sh    (env: RUNS=5 SCENARIOS=sz5gb_raw PGO_OUT)
# Needs: pgo-out/rustnzb.profdata from workload.sh, docker, jq.
set -euo pipefail
# shellcheck source=scripts/pgo/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

need docker; need jq; need git
RUNS="${RUNS:-5}"
SCENARIOS="${SCENARIOS:-sz5gb_raw}"
PROFILE="$PGO_OUT/rustnzb.profdata"
[ -s "$PROFILE" ] || die "missing $PROFILE; run scripts/pgo/workload.sh first"
export PGO_RAW_DIR="$PGO_OUT/unused-raw"; mkdir -p "$PGO_RAW_DIR"

timed_build() { # tag args...
    local t0; t0=$(date +%s)
    build_image "$@" --progress=plain >&2 2> >(tee "$PGO_OUT/build-${1//[:\/]/_}.log" >&2)
    echo $(( $(date +%s) - t0 ))
}
bin_size() { docker run --rm --entrypoint stat "$1" -c %s /usr/local/bin/rustnzb; }

log "building default image (no cache for a fair build time)"
T_DEF=$(timed_build rustnzb:pgo-default --no-cache)
log "building PGO image"
T_PGO=$(timed_build rustnzb:pgo-use --no-cache \
    --build-context "pgo-profile=$PGO_OUT" --build-arg PGO_PROFILE=rustnzb.profdata)
# The profile comes from a gnu build and is applied to musl: count LLVM's
# "no profile data" / "hash mismatch" warnings to see how much did not match.
PGO_WARN=$(grep -ciE 'no profile data available|control flow change detected|profile data.*(mismatch|malformed)' \
    "$PGO_OUT/build-rustnzb_pgo-use.log" || true)
S_DEF=$(bin_size rustnzb:pgo-default); S_PGO=$(bin_size rustnzb:pgo-use)

for i in $(seq "$RUNS"); do
    for v in default use; do
        RUSTNZB_IMAGE="rustnzb:pgo-$v"
        log "run $i/$RUNS: $v"
        run_bench "$PGO_OUT/compare/$v/run$i" "$SCENARIOS"
    done
done

echo "## PGO vs default ($(git -C "$PGO_REPO" rev-parse --short HEAD), $RUNS runs, scenarios: $SCENARIOS)"
echo
echo "| metric | default | PGO |"
echo "|---|---|---|"
echo "| build time (s, no cache) | $T_DEF | $T_PGO |"
echo "| binary size (bytes) | $S_DEF | $S_PGO |"
echo "| profile-use warnings (unmatched functions) | n/a | $PGO_WARN |"
stat_of() { # variant field -> "mean (min-max)" over all runs and scenarios
    # shellcheck disable=SC2016
    find "$PGO_OUT/compare/$1" -name 'benchmark_*.json' -print0 \
        | xargs -0 jq -s --arg f "$2" '[.[][] | .rustnzb[$f]] | "\((add/length)|floor) (\(min|floor)-\(max|floor))"' -r
}
echo "| throughput avg_speed_mbps mean (min-max) | $(stat_of default avg_speed_mbps) | $(stat_of use avg_speed_mbps) |"
echo "| CPU avg % mean (min-max) | $(stat_of default cpu_avg) | $(stat_of use cpu_avg) |"
