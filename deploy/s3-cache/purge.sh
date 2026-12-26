#!/usr/bin/env bash
# Kept for callers of the old cache deployment. The proxy owns no cache now.
set -euo pipefail

if (( $# != 0 )); then
    echo "purge.sh no longer accepts paths. No files were changed." >&2
    exit 2
fi

echo "Shared caching is disabled. No files or services were changed."
echo "For legacy cache retirement see deploy/s3-cache/README.md."
