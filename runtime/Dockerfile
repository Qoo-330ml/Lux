# Keep this digest fixed so application image rebuilds do not implicitly
# rebuild the operating-system dependency layer.
FROM debian:trixie-slim@sha256:3a39a0592364683e6bab97937b72cad5a8fa6dcbbee90edb3bb48c7f8e94f258

# Zero-FFmpeg / zero-Caddy minimal runtime image for Lux × Hexgate.
ARG LUX_RUNTIME_VERSION=trixie-zero-ffmpeg-v1

LABEL org.opencontainers.image.title="Lux Hex runtime" \
      org.opencontainers.image.version="$LUX_RUNTIME_VERSION" \
      org.opencontainers.image.description="Minimal zero-FFmpeg Debian Trixie runtime for Lux × Hexgate"

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      ca-certificates \
      curl \
      gosu \
      tini \
      tzdata; \
    mkdir -p /config /media /strm /usr/share/doc/lux; \
    rm -rf /var/lib/apt/lists/*

USER root
