# syntax=docker/dockerfile:1
# DuskRouter multi-stage musl build (plan Task 30 / spec SS13.1).
# Builder rust:1.100-alpine + musl-dev build-base cmake perl clang — the C
# toolchain aws-lc-rs (reqwest rustls) needs under musl. No glibc switch.
# Runtime: distroless static (CA certs baked by the base image), <=25 MB
# target (30 MB plan ceiling). ENTRYPOINT/CMD/HEALTHCHECK per plan.

FROM rust:1.100-alpine AS test
RUN apk add --no-cache musl-dev build-base cmake perl clang
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
COPY test-vectors/ ./test-vectors/
# 235 core tests + server tests must pass inside the image build, or the
# build stops here. Test output is parsed, never grep-counted.
RUN cargo test --workspace --release -- --test-threads=8

# `build` inherits from `test` so every `docker build` runs the full
# cargo test gate first - BuildKit skips stages nothing consumes.
FROM test AS build
RUN cargo build --release --bin duskrouter --target x86_64-unknown-linux-musl \
    && strip target/x86_64-unknown-linux-musl/release/duskrouter

# Named-volume first-use ownership for the nonroot runtime user.
# DEFECT 1: `COPY --from=prep /data /data` alone did NOT seed the
# volume with 65532 ownership (fresh volumes came up root:755, so the
# nonroot server could not create /data/duskrouter.sqlite). Docker
# only copies image-directory ownership into a fresh named volume
# when the directory exists in the final image layer WITH that
# ownership — `COPY --chown` on the target dir is what guarantees it.
FROM alpine:3 AS prep
RUN mkdir -p /data && chmod 700 /data

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=prep --chown=65532:65532 /data /data
COPY --from=build /src/target/x86_64-unknown-linux-musl/release/duskrouter /duskrouter
USER 65532:65532
EXPOSE 4141
# Container-internal bind stays 0.0.0.0 so Docker's published port (and
# compose-network peers) can reach the server; the host publish in
# compose.yaml decides LAN vs loopback exposure. The binary's own default
# (unset env) is loopback 127.0.0.1:4141 for host/tunnel-only runs.
ENV DUSKROUTER_LISTEN=0.0.0.0:4141 \
    DUSKROUTER_DATA_DIR=/data \
    TZ=America/New_York \
    RUST_LOG=info
HEALTHCHECK --interval=30s --timeout=3s --start-period=10s --retries=3 \
  CMD ["/duskrouter", "healthcheck"]
ENTRYPOINT ["/duskrouter"]
CMD ["serve"]
