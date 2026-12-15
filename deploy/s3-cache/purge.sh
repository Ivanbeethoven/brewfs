#!/usr/bin/env bash
# Purge the central BrewFS S3 cache.
#
# Use this when a volume is deleted/recreated and its S3 credentials or bucket
# are reused (so the cache key does not change). If each volume uses its own
# access key and you rotate that key on recreate, nginx's cache namespace
# changes automatically and this script is not required.
#
# Usage: sudo ./purge.sh [CACHE_DIR]
# Default CACHE_DIR: /var/cache/brewfs-s3
set -euo pipefail

CACHE_DIR="${1:-/var/cache/brewfs-s3}"

case "$CACHE_DIR" in
    /|/var|/var/cache|"")
        echo "refusing to purge unsafe cache directory: '$CACHE_DIR'" >&2
        exit 1
        ;;
esac

if [ "$(id -u)" -ne 0 ]; then
    echo "run as root (sudo) to purge $CACHE_DIR and restart nginx" >&2
    exit 1
fi

if ! command -v nginx >/dev/null 2>&1; then
    echo "nginx is not installed" >&2
    exit 1
fi

# Stop nginx first so no cache files or shared-memory metadata are in use.
if systemctl list-unit-files 2>/dev/null | grep -q '^nginx\.service'; then
    systemctl stop nginx
    rm -rf -- "$CACHE_DIR"
    install -d -m 0700 -o www-data -g www-data "$CACHE_DIR" 2>/dev/null || install -d -m 0700 "$CACHE_DIR"
    nginx -t
    systemctl start nginx
else
    # Non-systemd / custom-config deployments: stop by pid file if available.
    PID_FILE=/var/run/nginx.pid
    [ -f /var/run/nginx.pid ] || PID_FILE=/run/nginx.pid
    if [ -f "$PID_FILE" ]; then
        nginx -s stop || true
        sleep 1
    fi
    rm -rf -- "$CACHE_DIR"
    mkdir -p "$CACHE_DIR"
    nginx
fi

echo "purged central S3 cache: $CACHE_DIR"
