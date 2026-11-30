#!/usr/bin/env bash
# Generate a PGO profile for the musl release build (WI-4957, GH #328).
#
# 1. builds an instrumented image (PGO_GENERATE=1, -Cprofile-generate). It is
#    built for x86_64-unknown-linux-gnu with plain cargo, because
#    cargo-zigbuild's linker cannot link the musl profiler runtime
#    (`ld.lld: cannot open __llvm_profile_runtime`); the runtime-pgo-gen image
#    stage runs that binary on the alpine base via a bundled glibc. The final
#    PGO_PROFILE build stays musl and applies the same .profdata,
# 2. drives it with benchnzb against its mock NNTP server (no live Usenet),
# 3. merges the .profraw files with the llvm-profdata that matches the
#    release rustc's LLVM (llvm-tools installed in the pinned cross image),
# 4. writes pgo-out/rustnzb.profdata + pgo-out/PROVENANCE.txt.
#
# Usage: scripts/pgo/workload.sh            (env: SCENARIOS, CROSS_IMAGE, PGO_OUT)
# Needs: docker with buildx + compose >= 2.24, network access.
# Regenerate after any hot-path change (e.g. #327 decode buffer pool).
set -euo pipefail
# shellcheck source=scripts/pgo/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

need docker; need git; need sha256sum
SCENARIOS="${SCENARIOS:-verify,sz5gb_raw,sz5gb_par2,sz5gb_unpack}"
RAW="$PGO_OUT/raw"
RUSTNZB_IMAGE="rustnzb:pgo-gen"

[ -z "$(git -C "$PGO_REPO" status --porcelain)" ] || log "warning: dirty tree; provenance commit will not describe the profiled code"

rm -rf "$RAW"; mkdir -p "$RAW"; chmod 0777 "$RAW"   # container user must write here
export PGO_RAW_DIR="$RAW"

log "building instrumented image $RUSTNZB_IMAGE"
PGO_TARGET=runtime-pgo-gen build_image "$RUSTNZB_IMAGE" --build-arg PGO_GENERATE=1

log "running workload: $SCENARIOS"
run_bench "$PGO_OUT/workload-results" "$SCENARIOS"

n=$(find "$RAW" -name '*.profraw' -size +0 | wc -l)
[ "$n" -gt 0 ] || die "no .profraw written to $RAW (rustnzb not stopped gracefully, or not instrumented)"
log "$n profraw file(s)"

log "merging with llvm-profdata from $CROSS_IMAGE"
docker run --rm -v "$RAW:/raw:ro" -v "$PGO_OUT:/out" "$CROSS_IMAGE" bash -euc '
    rustup component add llvm-tools >/dev/null
    bin=$(find "$(rustc --print sysroot)" -name llvm-profdata -type f | head -1)
    test -x "$bin"
    "$bin" merge -sparse -o /out/rustnzb.profdata /raw/*.profraw
    { rustc -Vv; "$bin" --version; } > /out/toolchain.txt
'

{
    echo "commit:      $(git -C "$PGO_REPO" rev-parse HEAD)"
    echo "dirty:       $([ -z "$(git -C "$PGO_REPO" status --porcelain)" ] && echo no || echo YES)"
    echo "workload:    SCENARIOS=$SCENARIOS scripts/pgo/workload.sh"
    echo "profiled:    x86_64-unknown-linux-gnu (plain cargo); applied to the musl build"
    echo "cross image: $CROSS_IMAGE"
    echo "profraw:     $n files"
    echo "profdata:    rustnzb.profdata sha256 $(sha256sum "$PGO_OUT/rustnzb.profdata" | cut -d' ' -f1)"
    echo "--- toolchain"; cat "$PGO_OUT/toolchain.txt"
} > "$PGO_OUT/PROVENANCE.txt"
cat "$PGO_OUT/PROVENANCE.txt"
log "profile: $PGO_OUT/rustnzb.profdata"
