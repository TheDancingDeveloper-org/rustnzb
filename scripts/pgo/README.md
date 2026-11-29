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
