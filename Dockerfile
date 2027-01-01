# syntax=docker/dockerfile:1
# ==============================================================================
# Astrea SDA API: production image
#
# Base images are pinned by digest. To update one, change the tag and the digest together
# (`docker buildx imagetools inspect <image:tag>` prints the digest).
# ==============================================================================

# ------------------------------------------------------------------------------
# Build and test. A failing test fails the image build.
# ------------------------------------------------------------------------------
FROM rust:1.98.1-alpine3.24@sha256:7cc1c22d77d9432f7fe012a70e6d3e555af54c2a6832700ed7d553f1769ae89f AS builder

WORKDIR /usr/src/astrea-sda-api

RUN apk add --no-cache build-base musl-dev pkgconfig openssl-dev openssl-libs-static curl

# Compile dependencies, including the dev-dependencies the tests need, against an empty crate.
# This layer is reused until Cargo.toml or Cargo.lock changes.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && \
    touch src/lib.rs && \
    echo "fn main() {}" > src/main.rs && \
    cargo build --release --locked && \
    cargo test --release --locked --no-run && \
    rm -rf src

COPY src ./src
COPY tests ./tests
COPY migrations ./migrations
COPY viewer ./viewer
# The contract test compares the generated spec with this file.
COPY api-docs/openapi.json ./api-docs/openapi.json

# Newer mtimes than the empty crate, so cargo rebuilds the application.
RUN touch src/lib.rs src/main.rs

# The tests use in-memory storage. For this command only: the image itself starts in production mode.
RUN ASTREA_ENV=development cargo test --release --offline --locked
RUN cargo build --release --offline --locked

# ------------------------------------------------------------------------------
# CesiumJS bundle for /viewer (version pinned in scripts/fetch-cesium.sh)
# ------------------------------------------------------------------------------
FROM node:22.24.0-alpine3.24@sha256:c61d3350ca158f233d0089b94230c2225bbad04cf25d7c7b9f7dd1a113ff8a75 AS cesium
WORKDIR /work
RUN apk add --no-cache tar
COPY scripts/fetch-cesium.sh ./
RUN ./fetch-cesium.sh /cesium

# ------------------------------------------------------------------------------
# Runtime: the API binary and static viewer assets only. TLS terminates in front of it.
# ------------------------------------------------------------------------------
FROM alpine:3.24.4@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf AS runner

WORKDIR /app

RUN apk add --no-cache ca-certificates tzdata && \
    addgroup -S -g 10001 astrea && adduser -S -D -H -u 10001 -G astrea astrea

# Owned by root, so the running process cannot modify its own binary or assets.
COPY --from=builder /usr/src/astrea-sda-api/target/release/astrea-sda-api /app/astrea-sda-api
COPY --from=cesium /cesium /app/viewer/cesium

# Numeric, so Kubernetes `runAsNonRoot` can verify it.
USER 10001:10001

ENV HOST=0.0.0.0 \
    PORT=8080 \
    VIEWER_ASSETS_DIR=/app/viewer/cesium
EXPOSE 8080

# Liveness only: a database outage must not restart the container. Use /ready for traffic routing.
HEALTHCHECK --interval=15s --timeout=3s --start-period=20s --retries=3 \
  CMD wget -q -O /dev/null "http://127.0.0.1:${PORT}/health" || exit 1

CMD ["/app/astrea-sda-api"]
