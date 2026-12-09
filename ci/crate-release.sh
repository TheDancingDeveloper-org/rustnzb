# Shared by ci/tasks/release-crates and ci/tasks/crate-standalone-check;
# source it, do not run it. POSIX sh only. Expects to run from the monorepo
# root.

crate_list=ci/nzb-crates.txt

# crate_names — the synced crates, in publish order.
crate_names() {
    grep -v '^[[:space:]]*\(#\|$\)' "$crate_list"
}

# crate_field <file> <key> — first `<key> = "value"` line's value.
crate_field() {
    grep -m1 "^$2[[:space:]]*=" "$1" | sed 's/[^"]*"\([^"]*\)".*/\1/'
}

# crate_version <crate> — the monorepo's version (the monorepo owns them).
crate_version() {
    crate_field "crates/$1/Cargo.toml" version
}

# crate_slug <crate> — owner/repo of the standalone repository.
crate_slug() {
    crate_field "crates/$1/Cargo.toml" repository | sed 's#https://github.com/##; s#\.git$##'
}

# crate_published <crate> <version> — true when crates.io already serves that
# version. CRATES_IO_API overrides the endpoint (tests point it at a directory
# of <crate>/<version> files via file://).
crate_published() {
    curl -fsS -o /dev/null -A "rustnzb-ci-release" \
        "${CRATES_IO_API:-https://crates.io/api/v1/crates}/$1/$2" 2>/dev/null
}

# crate_siblings <dir> <self> — the synced crates (other than <self>) that any
# Cargo.toml under <dir> depends on, one per line, in publish order.
crate_siblings() {
    _manifests=$(find "$1" -name Cargo.toml -not -path '*/target/*' | LC_ALL=C sort)
    for _s in $(crate_names); do
        [ "$_s" = "$2" ] && continue
        # shellcheck disable=SC2086
        if grep -Eq "^(${_s}[[:space:]]*[=.]|\\[[a-z.-]*dependencies\\.${_s}\\])" $_manifests; then
            printf '%s\n' "$_s"
        fi
    done
}
