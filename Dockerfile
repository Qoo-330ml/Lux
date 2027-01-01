ARG LUX_RUNTIME_IMAGE=lux-runtime:hex-distroless-v1

FROM node:22-bookworm-slim AS web-builder

WORKDIR /src/web
COPY web/package.json web/pnpm-lock.yaml web/pnpm-workspace.yaml ./
RUN corepack enable \
    && corepack prepare pnpm@11.9.0 --activate \
    && pnpm install --frozen-lockfile

# Copy only build inputs (tests are excluded so test edits never invalidate the web build).
COPY web/index.html web/tsconfig.json web/vite.config.ts ./
COPY web/public ./public
COPY web/scripts ./scripts
COPY web/src ./src
COPY hex-web/src /src/hex-web/src
COPY hex-web/public /src/hex-web/public
RUN pnpm build

# Split built SPA into rarely-changing static brand assets vs hashed app bundles
# so routine UI updates only transfer the small hashed app layer.
RUN mkdir -p /out-static /out-app \
    && cp -a dist/. /out-app/ \
    && for d in source-icons avatars; do \
         if [ -d "/out-app/${d}" ]; then \
           mv "/out-app/${d}" "/out-static/${d}"; \
         fi; \
       done \
    && for f in lux-poster-wall.jpg favicon.svg favicon-white.svg logo.svg logo-black.svg logo-white.svg media-capability-probe.html media-capability-probe.js icons.png avater.jpg logo.png notification-default.png; do \
         for ext in "" ".gz"; do \
           if [ -f "/out-app/${f}${ext}" ]; then \
             mv "/out-app/${f}${ext}" "/out-static/${f}${ext}"; \
           fi; \
         done; \
       done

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
    && apt-get install -y --no-install-recommends pkg-config libsqlite3-dev lld \
    && rm -rf /var/lib/apt/lists/*

# Use lld instead of single-threaded GNU ld to speed up ThinLTO final linking on amd64 & arm64.
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=lld" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=lld"

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/lux-plugin-protocol/Cargo.toml crates/lux-plugin-protocol/Cargo.toml
COPY crates/lux-plugin-supervisor/Cargo.toml crates/lux-plugin-supervisor/Cargo.toml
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

# Tier 1 cache: third-party dependencies only (changes only when Cargo.toml / Cargo.lock changes).
# Build `luxd` as `--lib` to preserve exact workspace feature unification while skipping
# wasted ThinLTO binary linking of the placeholder `luxd` executable.
RUN mkdir -p src/bin \
        crates/lux-plugin-protocol/src \
        crates/lux-plugin-supervisor/src \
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
    && printf 'pub fn placeholder() {}\n' > crates/lux-plugin-supervisor/src/lib.rs \
    && printf 'fn main() {}\n' > crates/lux-plugin-cli/src/main.rs \
    && for crate in hexgate-core hexgate-db hexgate-p115 hexgate-drivers hexgate-sources hexgate-services hexgate-strm hexgate-upload hexgate-organizer hexgate-subscription hexgate-server; do \
         printf 'pub fn placeholder() {}\n' > "crates/${crate}/src/lib.rs"; \
       done \
    && printf 'fn main() {}\n' > crates/hexgate-server/src/main.rs \
    && cargo build --profile release-docker --locked --lib

# Tier 2a cache: foundation & domain workspace crates (everything except high-churn hexgate-server).
COPY crates/lux-plugin-protocol ./crates/lux-plugin-protocol
COPY crates/lux-plugin-supervisor ./crates/lux-plugin-supervisor
COPY crates/hexgate-core ./crates/hexgate-core
COPY crates/hexgate-db ./crates/hexgate-db
COPY crates/hexgate-p115 ./crates/hexgate-p115
COPY crates/hexgate-drivers ./crates/hexgate-drivers
COPY crates/hexgate-organizer ./crates/hexgate-organizer
COPY crates/hexgate-strm ./crates/hexgate-strm
COPY crates/hexgate-upload ./crates/hexgate-upload
COPY crates/hexgate-services ./crates/hexgate-services
COPY crates/hexgate-subscription ./crates/hexgate-subscription
COPY crates/hexgate-sources ./crates/hexgate-sources
RUN find \
        crates/lux-plugin-protocol \
        crates/lux-plugin-supervisor \
        crates/hexgate-core \
        crates/hexgate-db \
        crates/hexgate-p115 \
        crates/hexgate-drivers \
        crates/hexgate-organizer \
        crates/hexgate-strm \
        crates/hexgate-upload \
        crates/hexgate-services \
        crates/hexgate-subscription \
        crates/hexgate-sources \
        -type f -name '*.rs' -exec touch {} + \
    && cargo build --profile release-docker --locked --lib

# Tier 2b cache: high-churn hexgate-server crate (route/scheduler/state edits reuse Tier 1 + 2a).
COPY crates/hexgate-server ./crates/hexgate-server
RUN find crates/hexgate-server -type f -name '*.rs' -exec touch {} + \
    && cargo build --profile release-docker --locked --lib

# Tier 3 cache: compile Lux main binary (src/) reusing cached third-party + all workspace rlibs.
# Move the final stripped binary to /out/luxd and drop single-use target/ intermediates from this
# final builder layer so GHA cache export stays small and fast (Tier 1/2a/2b layers retain target/).
COPY build.rs ./build.rs
COPY src ./src
COPY assets ./assets
# Plugin UI kit embeds the Lux design tokens verbatim (single source of truth, see plugin_ui_kit.rs).
COPY web/src/styles/01-tokens.css ./web/src/styles/01-tokens.css
COPY migrations ./migrations
COPY migrations-postgres ./migrations-postgres
COPY logo.svg ./logo.svg
RUN touch build.rs \
    && find src -type f -name '*.rs' -exec touch {} + \
    && cargo build --profile release-docker --locked --bin luxd \
    && mkdir -p /out \
    && mv target/release-docker/luxd /out/luxd \
    && rm -rf target

# Final zero-shell Distroless Debian 12 image (ordered least-changing -> most-changing).
FROM ${LUX_RUNTIME_IMAGE}

ARG LUX_VERSION=dev
ARG LUX_REVISION=unknown
LABEL org.opencontainers.image.title="Lux" \
      org.opencontainers.image.version="$LUX_VERSION" \
      org.opencontainers.image.revision="$LUX_REVISION" \
      org.opencontainers.image.description="Pure-Rust zero-FFmpeg Distroless unified Lux media server with built-in cloud, STRM, and subscription engine"

# Layer 1 (rarely changes): font license, bundled default plugins (~2.7 MB), and static brand assets (~1.6 MB)
COPY --from=builder /src/assets/fonts/SmileySans-LICENSE.txt /usr/share/doc/lux/SmileySans-LICENSE.txt
COPY --from=bundled-plugins /out-bundled-plugins /usr/local/share/lux/bundled-plugins
COPY --from=web-builder /out-static /usr/local/share/lux/web

# Layer 2 (changes on backend updates): stripped ThinLTO luxd binary
COPY --from=builder /out/luxd /usr/local/bin/luxd

# Layer 3 (changes on frontend updates): hashed JS/CSS SPA bundles (~5.8 MB)
COPY --from=web-builder /out-app /usr/local/share/lux/web

ENV LUX_HTTP_ADDR=0.0.0.0:8097 \
    LUX_CONFIG_DIR=/config \
    LUX_WEB_DIR=/usr/local/share/lux/web \
    LUX_BUNDLED_PLUGINS_DIR=/usr/local/share/lux/bundled-plugins \
    LUX_SCAN_CONCURRENCY=4 \
    MALLOC_ARENA_MAX=2 \
    _RJEM_MALLOC_CONF=background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000,narenas:4 \
    RUST_LOG=luxd=info,tower_http=info,hexgate_server=info \
    TZ=UTC

# Keep root (0:0) so bind-mounted NAS directories work without a UID/GID handoff
# or recursive ownership rewrite at startup.
USER 0:0

VOLUME ["/config", "/media", "/strm"]
EXPOSE 8097

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/luxd", "--healthcheck"]

ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["/usr/local/bin/luxd"]
