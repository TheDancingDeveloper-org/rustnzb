#!/bin/sh
# Tests for ci/crate-export.sh's manifest rewrite. POSIX sh; run from the
# monorepo root: sh ci/tests/crate-export.sh
set -eu

lib=$(pwd)/ci/crate-export.sh
. "$lib"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
fails=0

cat >Cargo.toml <<'TOML'
[workspace]
members = []

[workspace.package]
edition = "2024"
rust-version = "1.100" # floor note

[workspace.dependencies]
tokio = { version = "1", features = ["full"] }
utoipa = { version = "5", features = ["axum_extras", "chrono"] }
rust-par2 = { version = "0.1.3" }
md-5 = "0.11"
serde = { version = "1", default-features = false }
mock-nntp-server = { version = "0.1.0", path = "crates/mock-nntp-server" }
unversioned = { path = "crates/unversioned" }
TOML

# expect <name> <input> <expected output>
expect() {
    printf '%s\n' "$2" >m.toml
    if ! crate_export_manifest m.toml nzb-x 2>err.txt; then
        printf 'FAIL %s: rewrite failed: %s\n' "$1" "$(cat err.txt)"; fails=$((fails + 1)); return
    fi
    if [ "$(cat m.toml)" != "$3" ]; then
        printf 'FAIL %s:\n  got:  %s\n  want: %s\n' "$1" "$(cat m.toml)" "$3"; fails=$((fails + 1)); return
    fi
    printf 'ok   %s\n' "$1"
}

# refuse <name> <input> <stderr fragment>
refuse() {
    printf '%s\n' "$2" >m.toml
    if crate_export_manifest m.toml nzb-x 2>err.txt; then
        printf 'FAIL %s: accepted, wrote: %s\n' "$1" "$(cat m.toml)"; fails=$((fails + 1)); return
    fi
    if ! grep -qF "$3" err.txt; then
        printf 'FAIL %s: wrong error: %s\n' "$1" "$(cat err.txt)"; fails=$((fails + 1)); return
    fi
    printf 'ok   %s\n' "$1"
}

expect dotted 'tokio.workspace = true' 'tokio = { version = "1", features = ["full"] }'
expect inline-bare 'utoipa = { workspace = true }' 'utoipa = { version = "5", features = ["axum_extras", "chrono"] }'
expect inline-bare-string 'md-5 = { workspace = true }' 'md-5 = "0.11"'
expect inline-features-merge 'utoipa = { workspace = true, features = ["uuid", "chrono"] }' \
    'utoipa = { version = "5", features = ["axum_extras", "chrono", "uuid"] }'
expect inline-features-new 'rust-par2 = { workspace = true, features = ["simd"] }' \
    'rust-par2 = { version = "0.1.3", features = ["simd"] }'
expect inline-string-features 'md-5 = { workspace = true, features = ["asm"], optional = true }' \
    'md-5 = { version = "0.11", features = ["asm"], optional = true }'
expect inline-optional 'tokio = { optional = true, workspace = true }' \
    'tokio = { version = "1", features = ["full"], optional = true }'
expect inline-override 'serde = { workspace = true, default-features = true }' \
    'serde = { version = "1", default-features = true }'
expect self-nested 'nzb-x = { workspace = true }' 'nzb-x = { path = ".." }'
expect rust-version 'rust-version.workspace = true' 'rust-version = "1.100"'
expect rust-version-comment 'rust-version.workspace = true # floor' 'rust-version = "1.100"'
expect rust-version-inline 'rust-version = { workspace = true }' 'rust-version = "1.100"'
expect lints-table '[lints]
workspace = true' ''
expect lints-table-comment '[lints] # inherit
workspace = true # yes' ''
expect lints-table-gap '[lints]

# inherit
workspace = true' ''
expect lints-dotted 'lints.workspace = true' ''
expect lints-inline 'lints = { workspace = true }' ''
expect lints-other-keys '[lints]
rust.unused = "warn"' '[lints]
rust.unused = "warn"'
expect lints-subtable '[lints.clippy]
all = "warn"' '[lints.clippy]
all = "warn"'
expect plain 'anyhow = "1"' 'anyhow = "1"'
expect dev-sibling-workspace '[dev-dependencies]
mock-nntp-server = { workspace = true }' '[dev-dependencies]
mock-nntp-server = { version = "0.1.0" }'
expect dev-sibling-workspace-dotted '[dev-dependencies]
mock-nntp-server.workspace = true' '[dev-dependencies]
mock-nntp-server = { version = "0.1.0" }'
expect dev-sibling-inline '[dev-dependencies]
mock-nntp-server = { version = "0.1.0", path = "../mock-nntp-server" }' '[dev-dependencies]
mock-nntp-server = { version = "0.1.0" }'
refuse dev-sibling-unversioned-inline '[dev-dependencies]
mock-nntp-server = { path = "../mock-nntp-server" }' 'sibling path dependency without a version'
refuse inline-path 'unversioned = { workspace = true }' 'path dependency without a version'
refuse dev-sibling-unversioned-workspace '[dev-dependencies]
unversioned = { workspace = true }' 'path dependency without a version'
refuse inline-missing 'nope = { workspace = true, optional = true }' '[workspace.dependencies] has no nope'
refuse other-inheritance 'version.workspace = true' 'has no version'
refuse inheritance-multiline 'utoipa = { workspace = true,' 'unsupported workspace inheritance'

# crate_export_check_paths: out-of-crate reads are refused, in-crate ones pass.
mkdir -p pc/src pc/tests
# check <name> <ok|bad> <rust source> [file under pc/]
check() {
    printf '%s\n' "$3" >"pc/$4"
    if crate_export_check_paths pc 2>err.txt; then got=ok; else got=bad; fi
    if [ "$got" = "$2" ]; then printf 'ok   %s\n' "$1"
    else printf 'FAIL %s: got %s, want %s\n' "$1" "$got" "$2"; fails=$((fails + 1)); fi
    rm -f "pc/$4"
}
check path-in-crate ok 'const A: &str = include_str!("../tests/fixtures/a.json");' src/lib.rs
check path-same-dir ok 'const A: &str = include_str!("data.txt");' src/lib.rs
check path-escape bad 'const A: &str = include_str!("../../../apps/x/config.toml");' src/lib.rs
check path-escape-bytes bad 'const A: &[u8] = include_bytes!("../../x.bin");' src/lib.rs
check path-escape-tests bad 'const A: &str = include_str!("../../x");' tests/t.rs
check manifest-dir-in ok 'let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/f");' src/lib.rs
check manifest-dir-out bad 'let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../x");' src/lib.rs
check dotdot-in-string ok 'assert!(safe("../etc"));' src/lib.rs

[ "$fails" -eq 0 ] || { printf '%s failure(s)\n' "$fails"; exit 1; }
