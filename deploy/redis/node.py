"""Run one persistent data node or Sentinel using a dedicated state directory."""
import argparse
import ipaddress
import os
import re
from pathlib import Path

from ha_common import config, endpoint, publish, secret


def start(cfg, kind, index, root, bootstrap=False):
    single = cfg.get("mode") == "standalone"
    if single and (kind != "nodes" or index != 0):
        raise ValueError("standalone supports only nodes 0")
    root = root.resolve(strict=True)
    conf = root / "redis.conf"
    os.chdir(root)
    if bootstrap:
        if any(root.iterdir()):
            raise ValueError("bootstrap requires a new empty directory")
        host, port = endpoint(cfg[kind][index])
        master, master_port = endpoint(cfg["nodes"][0])
        ipaddress.IPv4Address(host)
        ipaddress.IPv4Address(master)
        password = secret(cfg, "redis").decode()
        monitor = None if single else secret(cfg, "sentinel").decode()
        for value in ([password] if single else [password, monitor]):
            if not re.fullmatch(r"[a-zA-Z0-9_-]{32,128}", value):
                raise ValueError("use separate 32+ character base64url secrets")
        if password == monitor:
            raise ValueError("data and Sentinel secrets must differ")
        lines = [f"bind {host}", f"port {port}", "protected-mode yes", "dir ."]
        if kind == "nodes":
            lines += [
                f"requirepass {password}", f"masterauth {password}",
                "databases 16", "appendonly yes", "appendfsync always",
                "no-appendfsync-on-rewrite no", "aof-load-truncated no",
                "save 900 1", "stop-writes-on-bgsave-error yes",
                "maxmemory-policy noeviction", f"maxmemory {int(cfg['memory_bytes'])}",
                "min-replicas-to-write 0" if single else "min-replicas-to-write 1",
                "min-replicas-max-lag 5",
                "replica-read-only yes", "repl-diskless-sync-delay 1",
            ]
            if index:
                lines.append(f"replicaof {master} {master_port}")
        else:
            name = cfg["volume"]
            down = int(cfg.get("down_ms", 5000))
            lines += [
                f"requirepass {monitor}", f"sentinel monitor {name} {master} {master_port} 2",
                f"sentinel auth-pass {name} {password}",
                f"sentinel down-after-milliseconds {name} {down}",
                f"sentinel failover-timeout {name} 60000",
                f"sentinel parallel-syncs {name} 1",
            ]
        publish(conf, ("\n".join(lines) + "\n").encode())
    if not conf.is_file():
        raise ValueError("missing persisted config; refusing automatic initialization")
    if single and not bootstrap:
        manifest = root / "appendonlydir" / "appendonly.aof.manifest"
        if not manifest.is_file() or not manifest.stat().st_size:
            raise ValueError("missing standalone AOF manifest; refusing empty restart")
    cmd = "redis-server" if kind == "nodes" else "redis-sentinel"
    os.execlp(cmd, cmd, str(conf))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("config")
    parser.add_argument("kind", choices=["nodes", "sentinels"])
    parser.add_argument("index", type=int, choices=range(3))
    parser.add_argument("root", type=Path)
    parser.add_argument("--bootstrap", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    start(config(args.config), args.kind, args.index, args.root, args.bootstrap)
