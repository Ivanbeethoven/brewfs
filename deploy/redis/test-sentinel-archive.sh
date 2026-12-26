#!/usr/bin/env bash
# Offline Redis-only drill. No host mounts, ports, endpoints or credentials.
set -euo pipefail
docker run --rm -i --network none --read-only --user redis --pull=never \
    --tmpfs /lab:rw,noexec,nosuid,nodev,mode=1777,size=64m \
    --entrypoint sh redis:7.2-alpine -seu <<'LAB'
cd /lab
r() { redis-cli --raw -h 127.0.0.1 -p "$@"; }
wait_until() {
    n=0
    until "$@" 2>/dev/null; do
        n=$((n + 1))
        if [ "$n" -ge 240 ]; then
            echo "Timeout waiting for $*" >&2
            tail -n 8 /lab/*/log >&2 || :
            exit 1
        fi
        sleep .25
    done
}
up() { [ "$(r "$1" PING)" = PONG ]; }
start() {
    port=$1
    shift
    mkdir -p "/lab/$port"
    redis-server --bind 127.0.0.1 --port "$port" --dir "/lab/$port" \
        --logfile "/lab/$port/log" --daemonize yes --save "" \
        --appendonly yes --appendfsync everysec --maxmemory-policy noeviction \
        --repl-diskless-sync-delay 0 "$@"
    wait_until up "$port"
}
linked() { r "$1" INFO replication | tr -d '\r' | grep -qx 'master_link_status:up'; }
discover() { r "$1" SENTINEL get-master-addr-by-name brewfs | tail -1; }
ready() {
    r "$1" SENTINEL ckquorum brewfs | grep -q '^OK 3 ' &&
    r "$1" SENTINEL master brewfs | grep -A1 '^num-slaves$' | grep -qx 2
}
commit() {
    # WAITAOF must use the very same connection as the test write.
    outcome=$(printf 'SET marker %s\nWAITAOF 1 %s 10000\n' "$2" "$3" | r "$1" | tr '\n' ' ')
    [ "$outcome" = "OK 1 $3 " ] || { echo "unexpected write result $outcome"; exit 1; }
}
start 6379 --min-replicas-to-write 1 --min-replicas-max-lag 5
for replica in 6380 6381; do
    start "$replica" --dbfilename point.rdb --replicaof 127.0.0.1 6379 --min-replicas-to-write 1 --min-replicas-max-lag 5
    wait_until linked "$replica"
done
for s in 26379 26380 26381; do
    mkdir "/lab/$s"
    cat >"/lab/$s/sentinel.conf" <<EOF
bind 127.0.0.1
port $s
dir /lab/$s
logfile /lab/$s/log
daemonize yes
sentinel monitor brewfs 127.0.0.1 6379 2
sentinel down-after-milliseconds brewfs 3000
sentinel failover-timeout brewfs 20000
EOF
    redis-sentinel "/lab/$s/sentinel.conf"
done
for s in 26379 26380 26381; do wait_until ready "$s"; done
commit 6379 before 2
echo "PASS three sentinels and primary + two replicas synced to AOF"

# Snapshot a replica. Check the restored marker to exclude any earlier synchronization dump.
saved() {
    [ -s /lab/6380/point.rdb ] &&
    r 6380 INFO persistence | tr -d '\r' | grep -qx 'rdb_bgsave_in_progress:0'
}
[ "$(r 6380 BGSAVE)" = "Background saving started" ]
wait_until saved
mkdir /lab/6390
cp /lab/6380/point.rdb /lab/6390/dump.rdb
sha256sum /lab/6380/point.rdb | cut -d' ' -f1 | sed 's|$|  /lab/6390/dump.rdb|' | sha256sum -c -
redis-check-rdb /lab/6390/dump.rdb >/dev/null
commit 6379 newer 2
start 6390 --appendonly no
[ "$(r 6390 GET marker)" = before ]
echo "PASS older snapshot restored independently of newer writes"

# Only this network-isolated container sees this synthetic primary.
r 6379 SHUTDOWN NOSAVE
promoted() {
    primary=$(discover 26379)
    case "$primary" in 6380) remaining=6381 ;; 6381) remaining=6380 ;; *) return 1 ;; esac
    [ "$(discover 26380)" = "$primary" ] &&
    [ "$(discover 26381)" = "$primary" ] &&
    [ "$(r "$primary" ROLE | head -1)" = master ] &&
    [ "$(r "$remaining" INFO replication | tr -d '\r' | grep '^master_port:')" = "master_port:$primary" ] &&
    linked "$remaining"
}
wait_until promoted
[ "$(r "$primary" GET marker)" = newer ]
commit "$primary" promoted 1
[ "$(r "$remaining" GET marker)" = promoted ]
echo "PASS agreed on primary $primary, latest marker preserved and writes replicated"

mkdir /lab/6391
cp -R /lab/6379/appendonlydir /lab/6391/
start 6391
[ "$(r 6391 GET marker)" = newer ]
echo "PASS Redis 7 multipart AOF restored without dump.rdb"
LAB
