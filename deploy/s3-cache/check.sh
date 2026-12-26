#!/usr/bin/env bash
# Offline deployment regression checks. No services, mounts or root required.
set -euo pipefail
cd -- "$(dirname -- "$0")"

grep -Eq '^[[:space:]]*proxy_cache off;' nginx.conf
if grep -E '^[[:space:]]*proxy_cache' nginx.conf | grep -Ev '^[[:space:]]*proxy_cache off;$'; then
    echo "unexpected proxy cache configuration" >&2
    exit 1
fi
grep -Fq 'proxy_set_header Host $http_host;' nginx.conf
grep -Fq 'proxy_set_header Range $http_range;' nginx.conf
grep -Fq 'proxy_set_header Authorization $http_authorization;' nginx.conf
grep -Fq 'proxy_pass http://127.0.0.1:9000;' nginx.conf

bash -n purge.sh
# Empty PATH prevents invocation of external maintenance commands.
PATH='' "$BASH" purge.sh
rc=0
PATH='' "$BASH" purge.sh unused-path || rc=$?
test "$rc" -eq 2
