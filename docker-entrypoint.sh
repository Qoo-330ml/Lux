#!/bin/sh
set -eu

config_dir="${LUX_CONFIG_DIR:-/config}"
if [ -L "$config_dir" ]; then
    echo "refusing symlinked config directory: $config_dir" >&2
    exit 1
fi
mkdir -p "$config_dir"
mkdir -p "$config_dir/plugins"

hexgate_dir="${HEXGATE_DATA_DIR:-$config_dir/hexgate}"
if [ -L "$hexgate_dir" ]; then
    echo "refusing symlinked hexgate data directory: $hexgate_dir" >&2
    exit 1
fi
mkdir -p "$hexgate_dir"

# Ensure default /strm mount point exists if writable.
if [ ! -e /strm ]; then
    mkdir -p /strm 2>/dev/null || true
fi

# Lux × Hexgate runs as root so bind-mounted NAS directories remain usable
# regardless of the host-side UID/GID. Do not rewrite ownership of user data.
exec "$@"
