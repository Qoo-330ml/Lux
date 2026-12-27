# Stage 1: prepare mount-point directories and fetch tiny PID-1 reaper (tini).
FROM debian:bookworm-slim AS prep

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends tini; \
    mkdir -p /rootfs/config /rootfs/media /rootfs/strm /rootfs/usr/share/doc/lux; \
    rm -rf /var/lib/apt/lists/*

# Stage 2: ultra-lean zero-shell Distroless Debian 12 runtime
# (glibc 2.36 + libgcc_s + ca-certificates + tzdata, exact ABI match with rust:1.94-bookworm).
FROM gcr.io/distroless/cc-debian12

ARG LUX_RUNTIME_VERSION=hex-distroless-v1

LABEL org.opencontainers.image.title="Lux Hex Distroless runtime" \
      org.opencontainers.image.version="$LUX_RUNTIME_VERSION" \
      org.opencontainers.image.description="Zero-shell, zero-FFmpeg Distroless Debian 12 runtime for Lux × Hexgate"

COPY --from=prep /usr/bin/tini /usr/bin/tini
COPY --from=prep /rootfs /

USER 0:0
