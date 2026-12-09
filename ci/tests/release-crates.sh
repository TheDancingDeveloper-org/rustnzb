#!/bin/sh
# Tests for ci/tasks/release-crates --dry-run and ci/crate-release.sh. POSIX
# sh; run from the monorepo root: ci/tests/release-crates.sh
# A directory of <crate>/<version> files stands in for crates.io.
set -eu

. ci/crate-release.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fails=0

check() { # check <name> <exit status>
    if [ "$2" -eq 0 ]; then printf 'ok   %s\n' "$1"; else printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); fi
}

# Publish the first three crates only.
for c in $(crate_names | sed -n 1,3p); do
    mkdir -p "$work/api/$c"
    : >"$work/api/$c/$(crate_version "$c")"
done
export CRATES_IO_API="file://$work/api"

c1=$(crate_names | sed -n 1p)
c4=$(crate_names | sed -n 4p)
rc=0; crate_published "$c1" "$(crate_version "$c1")" || rc=$?
check "published crate is detected" "$rc"
rc=0; crate_published "$c4" "$(crate_version "$c4")" || rc=$?
[ "$rc" -ne 0 ]; check "unpublished crate is detected" $?
rc=0; crate_published "$c1" 99.0.0 || rc=$?
[ "$rc" -ne 0 ]; check "unpublished version is detected" $?

rc=0; crate_siblings crates/nzb-core nzb-core | grep -qx nzb-nntp || rc=$?
check "nzb-core sees nzb-nntp as a sibling" "$rc"
rc=0; crate_siblings crates/nzb-core nzb-core | grep -qx nzb-core || rc=$?
[ "$rc" -ne 0 ]; check "a crate is not its own sibling" $?

rc=0; out=$(ci/tasks/release-crates --dry-run 2>&1) || rc=$?
check "dry run exits 0" "$rc"
rc=0; printf '%s\n' "$out" | grep -q "$c1 .* is already on crates.io; skipping" || rc=$?
check "dry run skips a published crate" "$rc"
rc=0; printf '%s\n' "$out" | grep -q "plan for $c4 " || rc=$?
check "dry run plans the first unpublished crate" "$rc"
rc=0; printf '%s\n' "$out" | grep -q 'nothing changed' || rc=$?
check "dry run says it changed nothing" "$rc"
n=$(printf '%s\n' "$out" | grep -c 'plan for ' || true)
[ "$n" -eq $(($(crate_names | wc -l) - 3)) ]; check "dry run plans every unpublished crate" $?

rc=0; ci/tasks/release-crates --dry-run --only nope >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ]; check "unknown --only crate fails" $?
rc=0; ci/tasks/release-crates --bogus >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 2 ]; check "unknown flag exits 2" $?

[ "$fails" -eq 0 ] || { echo "$fails failure(s)"; exit 1; }
