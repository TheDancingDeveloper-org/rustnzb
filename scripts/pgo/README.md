# Instrumented PGO experiment (WI-4957, GH #328)

Opt-in only. The release workflow and every CI job build without a profile;
nothing depends on `pgo-out/`.

```bash
scripts/pgo/workload.sh     # instrumented build -> benchnzb mock-NNTP workload -> pgo-out/rustnzb.profdata
scripts/pgo/compare.sh      # default vs PGO: build time, binary size, throughput, CPU (RUNS=5)

# Build a PGO image by hand:
docker build --target runtime -t rustnzb:pgo \
  --build-context pgo-profile=pgo-out --build-arg PGO_PROFILE=rustnzb.profdata .
```

- `workload.sh` runs `SCENARIOS=verify,sz5gb_raw` by default (the SABnzbd
  comparison makes all four scenarios take over an hour; override with
  `SCENARIOS=...`). It exits non-zero and writes no profile when rustnzb
  errors (a 401 or other HTTP error on add), a scenario's rustnzb outcome is
  not `Succeeded`, the `.profraw` total is under `MIN_PROFRAW_BYTES` (1 MiB),
  or the merged profile is under `MIN_PROFDATA_BYTES` (64 KiB) or has maximum
  function count 0. It stops the orchestrator as soon as a rustnzb step fails.
  Needs `jq` on the host.
- The orchestrator's rustnzb token lasts 15 minutes; the client renews it every
  5 minutes, so long runs do not hit 401.
- The instrumented binary is built for `x86_64-unknown-linux-gnu` with plain
  `cargo`, not musl via `cargo zigbuild`: zig's linker fails on the profiler
  runtime (`ld.lld: error: cannot open __llvm_profile_runtime`). The
  `runtime-pgo-gen` image stage (opt-in, `PGO_GENERATE=1` only; the default
  `runtime` stage stays last) runs it on the alpine base through a bundled
  glibc loader. The final `PGO_PROFILE` build is unchanged: musl via zigbuild.
- Open question, checked by `compare.sh`: the profile is collected on gnu and
  applied to musl. Profiles are keyed on mangled function names and CFG
  hashes, so pure-Rust code should match, but target-specific code (and any
  symbol hash that differs per target) will not. `compare.sh` prints a
  "profile-use warnings" row, counting LLVM's "no profile data" and "control
  flow change" warnings from the PGO build log (`pgo-out/build-*.log`). A high
  count means the gnu profile does not apply cleanly; report it rather than
  trusting the numbers.
- `PGO_PROFILE` (Dockerfile build arg, default empty) adds
  `-Cprofile-use=/pgo/$PGO_PROFILE`; the file comes from the `pgo-profile`
  build context. `PGO_GENERATE=1` builds the instrumented binary
  (`-Cprofile-generate=/pgo-raw`). They are mutually exclusive.
- `llvm-profdata` is the one bundled with the pinned cross image's rustc
  (`llvm-tools`), so its LLVM matches the compiler. A profile from a different
  rustc, or from different source, is stale: regenerate after toolchain bumps
  and hot-path changes (#327 decode buffer pool).
- `benchnzb/docker-compose.pgo.yml` is the compose overlay used by both scripts.
  The benchmark also starts SABnzbd, as the harness always does.
- Provenance (commit, workload command, rustc, profdata sha256) is written to
  `pgo-out/PROVENANCE.txt`; copy it into `docs/internal/PERFORMANCE_STATUS.md`
  with the comparison table.
