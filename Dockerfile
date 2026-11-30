# syntax=docker/dockerfile:1.7

ARG CROSS_IMAGE=repo.indexarr.net/indexarr/rustnzb-ci-cross@sha256:0e13e607c7477fd4c69d21170479ef99ffc97c4ee24e3be23df2a1b86bee1fc5
ARG UNRAR_VERSION=7.2.3
ARG UNRAR_SHA256=3995af0aa32b1505a566da053725551a1f0698dc42b2fdf7ba7d65db0d004e33
ARG CARGO_AUDITABLE_VERSION=v0.7.7
ARG CARGO_AUDITABLE_SHA256=4c8d3b08c3c34e9f2333367224dbbfb4aab68067698b43de59fe19aded3416dd

# Opt-in PGO (WI-4957): an empty stage that `--build-context pgo-profile=<dir>`
# replaces with a directory holding the merged .profdata. Unused by default.
FROM scratch AS pgo-profile

FROM alpine:3.23 AS unrar-builder

ARG UNRAR_VERSION
ARG UNRAR_SHA256

RUN apk add --no-cache build-base curl \
    && curl -fsSLo /tmp/unrar.tar.gz \
        "https://www.rarlab.com/rar/unrarsrc-${UNRAR_VERSION}.tar.gz" \
    && echo "${UNRAR_SHA256}  /tmp/unrar.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/unrar.tar.gz -C /tmp \
    && make -C /tmp/unrar -j"$(getconf _NPROCESSORS_ONLN)" \
    && install -Dm755 /tmp/unrar/unrar /out/unrar

FROM --platform=$BUILDPLATFORM ${CROSS_IMAGE} AS builder

ARG TARGETPLATFORM
ARG RUSTNZB_BUILD_REF=local
ARG RELEASE_OPTIMIZED=false
# Opt-in PGO, both empty by default (default build unchanged). PGO_GENERATE=1
# builds an instrumented binary that writes .profraw to /pgo-raw at run time;
# PGO_PROFILE=<file> applies <file> from the `pgo-profile` build context with
# -Cprofile-use. See scripts/pgo/README.md.
ARG PGO_GENERATE=
ARG PGO_PROFILE=
ARG CARGO_AUDITABLE_VERSION
ARG CARGO_AUDITABLE_SHA256

WORKDIR /build

# Install and build the frontend only from its declared source and lockfile.
# Host node_modules, Angular output, and stale dist trees are excluded by
# .dockerignore and therefore cannot affect the runtime image.
COPY apps/rustnzb/frontend/package.json apps/rustnzb/frontend/package-lock.json apps/rustnzb/frontend/
RUN --mount=type=cache,target=/root/.npm,sharing=locked \
    npm --prefix apps/rustnzb/frontend ci --no-audit --no-fund
COPY apps/rustnzb/frontend apps/rustnzb/frontend
RUN npm --prefix apps/rustnzb/frontend run build -- --configuration=production \
    && test -s apps/rustnzb/frontend/dist/frontend/browser/index.html

# Cargo manifests and sources are copied only after the frontend dependency
# layer so ordinary application edits do not invalidate npm downloads.
COPY Cargo.toml Cargo.lock ./
COPY apps apps
COPY crates crates

# cargo-auditable embeds the exact crate versions in a `.dep-v0` section, so
# `syft` reads the dependencies from the shipped binary instead of guessing
# from the build tree. Pinned by version and tarball checksum.
RUN set -eu; \
    tarball=/tmp/cargo-auditable.tar.xz; \
    curl -fsSL -o "$tarball" \
        "https://github.com/rust-secure-code/cargo-auditable/releases/download/${CARGO_AUDITABLE_VERSION}/cargo-auditable-x86_64-unknown-linux-gnu.tar.xz"; \
    printf '%s  %s\n' "${CARGO_AUDITABLE_SHA256}" "$tarball" | sha256sum -c -; \
    mkdir -p /usr/local/lib/cargo-auditable; \
    tar -xJf "$tarball" -C /usr/local/lib/cargo-auditable --strip-components=1; \
    rm -f "$tarball"; \
    test -x /usr/local/lib/cargo-auditable/cargo-auditable

# The build uses only public crates.io dependencies for the rustnzb binary.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/build/target,sharing=locked \
    --mount=type=bind,from=pgo-profile,target=/pgo \
    set -eu; \
    case "$TARGETPLATFORM" in \
        linux/amd64) rust_target=x86_64-unknown-linux-musl ;; \
        linux/arm64) rust_target=aarch64-unknown-linux-musl ;; \
        *) printf 'unsupported target platform: %s\n' "$TARGETPLATFORM" >&2; exit 1 ;; \
    esac; \
    if [ "$RELEASE_OPTIMIZED" = true ]; then \
        export CARGO_PROFILE_RELEASE_LTO=thin \
            CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
            CARGO_PROFILE_RELEASE_STRIP=symbols; \
    fi; \
    if [ -n "$PGO_GENERATE" ] && [ -n "$PGO_PROFILE" ]; then \
        printf 'PGO_GENERATE and PGO_PROFILE are mutually exclusive\n' >&2; exit 1; \
    fi; \
    build=zigbuild; \
    if [ -n "$PGO_GENERATE" ]; then \
        # cargo-zigbuild's linker cannot link the profiler runtime
        # (`ld.lld: cannot open __llvm_profile_runtime`), so the instrumented
        # binary is built for the gnu host target with plain cargo. The
        # profile-use build below stays musl via zigbuild.
        test "$TARGETPLATFORM" = linux/amd64 \
            || { printf 'PGO_GENERATE supports linux/amd64 only\n' >&2; exit 1; }; \
        rust_target=x86_64-unknown-linux-gnu; \
        build=build; \
        export RUSTFLAGS="${RUSTFLAGS:-} -Cprofile-generate=/pgo-raw"; \
    elif [ -n "$PGO_PROFILE" ]; then \
        test -s "/pgo/$PGO_PROFILE" \
            || { printf 'PGO_PROFILE not found in pgo-profile context: %s\n' "$PGO_PROFILE" >&2; exit 1; }; \
        export RUSTFLAGS="${RUSTFLAGS:-} -Cprofile-use=/pgo/$PGO_PROFILE -Cllvm-args=-pgo-warn-missing-function"; \
    fi; \
    CARGO_TARGET_DIR=/build/target \
    RUSTC_WORKSPACE_WRAPPER=/usr/local/lib/cargo-auditable/cargo-auditable \
    CARGO_AUDITABLE_ORIG_ARGS='{"offline":false,"locked":true,"frozen":false,"config":[]}' \
    RUSTNZB_BUILD_REF="$RUSTNZB_BUILD_REF" \
        cargo "$build" --release --locked -p rustnzb \
            --features webdav,vendored-openssl --target "$rust_target"; \
    objdump -h "/build/target/$rust_target/release/rustnzb" | grep -q '\.dep-v0'; \
    mkdir -p /out; \
    cp "/build/target/$rust_target/release/rustnzb" /out/rustnzb; \
    if [ -n "$PGO_GENERATE" ]; then \
        # Ship the glibc the gnu binary links against, for the alpine-based
        # runtime-pgo-gen stage (loader + libs + NSS modules for DNS).
        mkdir -p /out/glibc; \
        ldd /out/rustnzb | awk '$3 ~ /^\// {print $3} $1 ~ /^\/.*ld-linux/ {print $1}' \
            | while read -r lib; do cp -L "$lib" /out/glibc/; done; \
        libdir=$(dirname "$(ldd /out/rustnzb | awk '/libc\.so/ {print $3}')"); \
        for n in libnss_dns.so.2 libnss_files.so.2 libresolv.so.2; do \
            cp -L "$libdir/$n" /out/glibc/ 2>/dev/null || true; \
        done; \
    fi

# Opt-in (WI-4957): runtime for the PGO_GENERATE (gnu/glibc) instrumented
# binary. Never part of the default build: it sits before `runtime` so that
# `runtime` stays the last (default) stage. Build with
# `--target runtime-pgo-gen --build-arg PGO_GENERATE=1`. Mirrors `runtime`.
FROM lscr.io/linuxserver/baseimage-alpine:3.23@sha256:46d690858431e262d574274bb2863e1fbaf8de61c6f7677150dd79c2cc65cdcf AS runtime-pgo-gen
RUN apk add --no-cache 7zip ca-certificates curl libgcc libstdc++
COPY --from=builder /out/rustnzb /usr/local/lib/rustnzb-gnu/rustnzb
COPY --from=builder /out/glibc/ /usr/local/lib/rustnzb-gnu/glibc/
COPY --from=unrar-builder /out/unrar /usr/local/bin/unrar
COPY apps/rustnzb/root/ /
RUN printf '%s\n' '#!/bin/sh' \
        'd=/usr/local/lib/rustnzb-gnu' \
        'exec "$d"/glibc/ld-linux-x86-64.so.2 --library-path "$d"/glibc "$d"/rustnzb "$@"' \
        > /usr/local/bin/rustnzb \
    && chmod 0755 /usr/local/bin/rustnzb
EXPOSE 9090
VOLUME ["/config", "/data", "/downloads"]

FROM lscr.io/linuxserver/baseimage-alpine:3.23@sha256:46d690858431e262d574274bb2863e1fbaf8de61c6f7677150dd79c2cc65cdcf AS runtime

ARG RUSTNZB_BUILD_REF
ARG RUSTNZB_BUILD_CREATED=unknown

RUN apk add --no-cache \
        7zip \
        ca-certificates \
        curl \
        libgcc \
        libstdc++

COPY --from=builder /out/rustnzb /usr/local/bin/rustnzb
COPY --from=unrar-builder /out/unrar /usr/local/bin/unrar
COPY apps/rustnzb/root/ /

LABEL org.opencontainers.image.title="rustnzb" \
      org.opencontainers.image.description="A modern Usenet NZB downloader written in Rust" \
      org.opencontainers.image.source="https://github.com/TheDancingDeveloper-org/rustnzb" \
      org.opencontainers.image.url="https://rustnzb.dev" \
      org.opencontainers.image.documentation="https://github.com/TheDancingDeveloper-org/rustnzb#readme" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="$RUSTNZB_BUILD_REF" \
      org.opencontainers.image.revision="$RUSTNZB_BUILD_REF" \
      org.opencontainers.image.created="$RUSTNZB_BUILD_CREATED"

EXPOSE 9090
VOLUME ["/config", "/data", "/downloads"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -fsS http://127.0.0.1:9090/api/health || exit 1
