ARG LUX_RUNTIME_IMAGE=lux-runtime:trixie-jellyfin-ffmpeg7-v1

FROM node:22-bookworm-slim AS web-builder

WORKDIR /src/web
COPY web/package.json web/pnpm-lock.yaml ./
COPY web/pnpm-workspace.yaml ./
RUN corepack enable \
    && corepack prepare pnpm@11.9.0 --activate \
    && pnpm install --frozen-lockfile
COPY web ./
RUN pnpm build

FROM rust:1.94-bookworm AS bundled-plugins

ARG TARGETARCH
ARG BUNDLED_TMDB_VERSION=0.1.14
ARG BUNDLED_TMDB_SHA256_AMD64=549363f591cf4618a9b79a3c9d3e4a3c31ae9abfe3a83b462fc50df424458443
ARG BUNDLED_TMDB_SHA256_ARM64=7a73456f22c5a586c3735138390a7dc962c30c1b72f9b04210afac79c72c732e

# Fetch and SHA256-verify the pre-installed TMDb metadata scraper archive once per version
# so fresh instances install it offline during initial setup.
RUN set -eux; \
    arch="${TARGETARCH:-}"; \
    if [ -z "${arch}" ]; then \
      case "$(uname -m)" in \
        x86_64) arch="amd64" ;; \
        aarch64|arm64) arch="arm64" ;; \
        *) echo "unsupported host arch: $(uname -m)" >&2; exit 1 ;; \
      esac; \
    fi; \
    case "${arch}" in \
      amd64) plugin_arch="x86_64"; expected_sha256="${BUNDLED_TMDB_SHA256_AMD64}" ;; \
      arm64) plugin_arch="aarch64"; expected_sha256="${BUNDLED_TMDB_SHA256_ARM64}" ;; \
      *) echo "unsupported TARGETARCH: ${arch}" >&2; exit 1 ;; \
    esac; \
    mkdir -p /out-bundled-plugins; \
    archive="org.lux.tmdb-${BUNDLED_TMDB_VERSION}-linux-${plugin_arch}.zip"; \
    curl -fsSL --retry 3 --retry-delay 2 \
      "https://github.com/Qoo-330ml/Lux-plugins/releases/download/org.lux.tmdb/${archive}" \
      -o "/out-bundled-plugins/${archive}"; \
    echo "${expected_sha256}  /out-bundled-plugins/${archive}" | sha256sum -c -
FROM rust:1.94-bookworm AS builder

WORKDIR /src
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libsqlite3-dev \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/lux-plugin-protocol/Cargo.toml crates/lux-plugin-protocol/Cargo.toml
COPY crates/lux-plugin-supervisor/Cargo.toml crates/lux-plugin-supervisor/Cargo.toml
COPY crates/lux-plugin-cli/Cargo.toml crates/lux-plugin-cli/Cargo.toml

# Keep dependency compilation in a layer that is independent of application
# source changes. The real sources are copied below and reuse this target dir.
RUN mkdir -p src/bin crates/lux-plugin-protocol/src crates/lux-plugin-supervisor/src crates/lux-plugin-cli/src \
    && printf 'pub fn placeholder() {}\n' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && printf 'pub fn placeholder() {}\n' > crates/lux-plugin-protocol/src/lib.rs \
    && printf 'pub fn placeholder() {}\n' > crates/lux-plugin-supervisor/src/lib.rs \
    && printf 'fn main() {}\n' > crates/lux-plugin-cli/src/main.rs \
    && cargo build --release --locked --bin luxd

COPY build.rs ./build.rs
COPY crates ./crates
COPY src ./src
COPY assets ./assets
COPY migrations ./migrations
COPY migrations-postgres ./migrations-postgres
COPY logo.svg ./logo.svg
COPY web ./web
COPY --from=web-builder /src/web/dist ./web/dist

# Cargo fingerprints compare source mtimes. The placeholder files written in the
# dependency layer above are newer than the files copied from the build
# context, so a workspace crate would keep its empty placeholder build and the
# real crate would fail to resolve its modules. Touch the real sources so every
# workspace crate is rebuilt against them.
RUN find crates src -type f -name '*.rs' -exec touch {} +

RUN cargo build --release --locked --bin luxd

# Local builds use the `lux-runtime` bake target here. Published builds replace
# this argument with the per-architecture runtime image pinned by digest, so
# application releases reuse the same dependency layers.
FROM ${LUX_RUNTIME_IMAGE}

ARG LUX_VERSION=dev
ARG LUX_REVISION=unknown
LABEL org.opencontainers.image.title="Lux" \
      org.opencontainers.image.version="$LUX_VERSION" \
      org.opencontainers.image.revision="$LUX_REVISION"

COPY --from=builder /src/target/release/luxd /usr/local/bin/luxd
COPY --from=builder /src/assets/fonts/SmileySans-LICENSE.txt /usr/share/doc/lux/SmileySans-LICENSE.txt
COPY --from=bundled-plugins /out-bundled-plugins /usr/local/share/lux/bundled-plugins
COPY --from=web-builder /src/web/dist /usr/local/share/lux/web
COPY --chmod=0755 docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

ENV LUX_HTTP_ADDR=0.0.0.0:8097 \
    LUX_CONFIG_DIR=/config \
    LUX_WEB_DIR=/usr/local/share/lux/web \
    LUX_BUNDLED_PLUGINS_DIR=/usr/local/share/lux/bundled-plugins \
    LUX_SCAN_CONCURRENCY=4 \
    LUX_FFMPEG_CONCURRENCY=2 \
    MALLOC_ARENA_MAX=2 \
    _RJEM_MALLOC_CONF=background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000,narenas:4 \
    RUST_LOG=luxd=info,tower_http=info \
    TZ=UTC

# Keep the service as root so bind-mounted NAS directories work without a
# UID/GID handoff or a recursive ownership rewrite at startup.
USER root

VOLUME ["/config", "/media"]
EXPOSE 8097

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl --fail --silent http://127.0.0.1:8097/health/live || exit 1

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["/usr/local/bin/luxd"]
