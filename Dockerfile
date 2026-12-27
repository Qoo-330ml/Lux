ARG LUX_RUNTIME_IMAGE=lux-runtime:trixie-zero-ffmpeg-v1

FROM node:22-bookworm-slim AS web-builder

WORKDIR /src/web
COPY web/package.json web/pnpm-lock.yaml ./
COPY web/pnpm-workspace.yaml ./
RUN corepack enable \
    && corepack prepare pnpm@11.9.0 --activate \
    && pnpm install --frozen-lockfile
COPY web ./
RUN pnpm build

FROM node:22-bookworm-slim AS hex-web-builder

WORKDIR /src/hex-web
COPY hex-web/package.json hex-web/package-lock.json ./
RUN npm ci
COPY hex-web ./
ENV HEX_WEB_BASE=/hex/
RUN npm run build

FROM rust:1.94-bookworm AS builder

WORKDIR /src
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libsqlite3-dev \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/lux-plugin-protocol/Cargo.toml crates/lux-plugin-protocol/Cargo.toml
COPY crates/lux-plugin-cli/Cargo.toml crates/lux-plugin-cli/Cargo.toml
COPY crates/hexgate-core/Cargo.toml crates/hexgate-core/Cargo.toml
COPY crates/hexgate-db/Cargo.toml crates/hexgate-db/Cargo.toml
COPY crates/hexgate-p115/Cargo.toml crates/hexgate-p115/Cargo.toml
COPY crates/hexgate-drivers/Cargo.toml crates/hexgate-drivers/Cargo.toml
COPY crates/hexgate-sources/Cargo.toml crates/hexgate-sources/Cargo.toml
COPY crates/hexgate-services/Cargo.toml crates/hexgate-services/Cargo.toml
COPY crates/hexgate-strm/Cargo.toml crates/hexgate-strm/Cargo.toml
COPY crates/hexgate-upload/Cargo.toml crates/hexgate-upload/Cargo.toml
COPY crates/hexgate-organizer/Cargo.toml crates/hexgate-organizer/Cargo.toml
COPY crates/hexgate-subscription/Cargo.toml crates/hexgate-subscription/Cargo.toml
COPY crates/hexgate-server/Cargo.toml crates/hexgate-server/Cargo.toml

# Keep dependency compilation in a layer that is independent of application
# source changes. The real sources are copied below and reuse this target dir.
RUN mkdir -p src/bin \
        crates/lux-plugin-protocol/src \
        crates/lux-plugin-cli/src \
        crates/hexgate-core/src \
        crates/hexgate-db/src \
        crates/hexgate-p115/src \
        crates/hexgate-drivers/src \
        crates/hexgate-sources/src \
        crates/hexgate-services/src \
        crates/hexgate-strm/src \
        crates/hexgate-upload/src \
        crates/hexgate-organizer/src \
        crates/hexgate-subscription/src \
        crates/hexgate-server/src \
    && printf 'pub fn placeholder() {}\n' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && printf 'pub fn placeholder() {}\n' > crates/lux-plugin-protocol/src/lib.rs \
    && printf 'fn main() {}\n' > crates/lux-plugin-cli/src/main.rs \
    && for crate in hexgate-core hexgate-db hexgate-p115 hexgate-drivers hexgate-sources hexgate-services hexgate-strm hexgate-upload hexgate-organizer hexgate-subscription hexgate-server; do \
         printf 'pub fn placeholder() {}\n' > "crates/${crate}/src/lib.rs"; \
       done \
    && printf 'fn main() {}\n' > crates/hexgate-server/src/main.rs \
    && cargo build --release --locked --bin luxd

COPY build.rs ./build.rs
COPY crates ./crates
COPY src ./src
COPY assets ./assets
COPY migrations ./migrations
COPY migrations-postgres ./migrations-postgres
COPY logo.svg ./logo.svg

# Cargo fingerprints compare source mtimes. The placeholder files written in the
# dependency layer above are newer than the files copied from the build
# context, so a workspace crate would keep its empty placeholder build and the
# real crate would fail to resolve its modules. Touch the real sources so every
# workspace crate is rebuilt against them.
RUN find crates src -type f -name '*.rs' -exec touch {} +

RUN cargo build --release --locked --bin luxd

# Local builds use the `lux-runtime` bake target here (zero-FFmpeg Debian Trixie).
FROM ${LUX_RUNTIME_IMAGE}

ARG LUX_VERSION=dev
ARG LUX_REVISION=unknown
LABEL org.opencontainers.image.title="Lux × Hexgate" \
      org.opencontainers.image.version="$LUX_VERSION" \
      org.opencontainers.image.revision="$LUX_REVISION" \
      org.opencontainers.image.description="Pure-Rust zero-FFmpeg unified Lux media server with embedded Hexgate"

COPY --from=builder /src/target/release/luxd /usr/local/bin/luxd
COPY --from=builder /src/assets/fonts/SmileySans-LICENSE.txt /usr/share/doc/lux/SmileySans-LICENSE.txt
COPY --from=web-builder /src/web/dist /usr/local/share/lux/web
COPY --from=hex-web-builder /src/hex-web/dist /usr/local/share/lux/hex-web
COPY --chmod=0755 docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

ENV LUX_HTTP_ADDR=0.0.0.0:8097 \
    LUX_CONFIG_DIR=/config \
    LUX_WEB_DIR=/usr/local/share/lux/web \
    LUX_HEX_WEB_DIR=/usr/local/share/lux/hex-web \
    LUX_SCAN_CONCURRENCY=4 \
    MALLOC_ARENA_MAX=2 \
    _RJEM_MALLOC_CONF=background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000,narenas:4 \
    RUST_LOG=luxd=info,tower_http=info,hexgate_server=info \
    TZ=UTC

# Keep the service as root so bind-mounted NAS directories work without a
# UID/GID handoff or a recursive ownership rewrite at startup.
USER root

VOLUME ["/config", "/media", "/strm"]
EXPOSE 8097

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl --fail --silent http://127.0.0.1:8097/health/live || exit 1

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]
CMD ["/usr/local/bin/luxd"]
