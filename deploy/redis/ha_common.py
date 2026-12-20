"""Redis 7.2+ deployment helpers for an isolated BrewFS metadata volume."""
import collections
import contextlib
import fcntl
import json
import os
import re
import socket
import tempfile
from pathlib import Path

COMMIT = b"__brewfs:ha:commit"
LIMIT = 64 << 20


class Unavailable(Exception):
    pass


class Error(bytes):
    """RESP2 server error, including errors nested in EXEC replies."""


class Simple(bytes):
    pass


def encode(value):
    if isinstance(value, Error):
        return b"-" + value + b"\r\n"
    if isinstance(value, Simple):
        return b"+" + value + b"\r\n"
    if isinstance(value, int):
        return b":%d\r\n" % value
    if value is None:
        return b"$-1\r\n"
    if isinstance(value, bytes):
        return b"$%d\r\n" % len(value) + value + b"\r\n"
    return b"*%d\r\n" % len(value) + b"".join(map(encode, value))


def receive(stream, budget=None, depth=0):
    if budget is None:
        budget = [LIMIT]
    line = stream.readline(65537)
    if not line:
        raise EOFError
    budget[0] -= len(line)
    if not line.endswith(b"\r\n") or budget[0] < 0 or depth > 8:
        raise ValueError("invalid RESP frame")
    kind, body = line[:1], line[1:-2]
    if kind == b"+":
        return Simple(body)
    if kind == b"-":
        return Error(body)
    if kind == b":":
        return int(body)
    size = int(body)
    if size == -1 and kind in (b"*", b"$"):
        return None
    if not 0 <= size <= budget[0]:
        raise ValueError("invalid RESP size")
    if kind == b"*" and size <= 1_000_000:
        return [receive(stream, budget, depth + 1) for _ in range(size)]
    if kind == b"$":
        budget[0] -= size
        data = stream.read(size)
        if len(data) != size or stream.read(2) != b"\r\n":
            raise EOFError
        return data
    raise ValueError("unsupported RESP frame")


def config(path):
    cfg = json.loads(Path(path).read_text())
    if not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", cfg["volume"]):
        raise ValueError("invalid volume")
    if cfg.get("database", 0) not in range(16):
        raise ValueError("invalid Redis database")
    if cfg.get("mode") == "standalone-relay":
        if any(k in cfg for k in ("nodes", "sentinels", "gateway_ha", "redis_file", "state")):
            raise ValueError("standalone relay accepts only a gateway upstream")
        routes = cfg.get("gateway_relay")
        if (not isinstance(routes, list) or len(routes) != 1
                or endpoint(routes[0])[0] != "127.0.0.1"
                or endpoint(cfg["listen"])[1] == endpoint(routes[0])[1]):
            raise ValueError("use one local gateway and a separate relay port")
        return cfg
    if cfg.get("mode", "sentinel") not in ("standalone", "sentinel"):
        raise ValueError("unknown Redis mode")
    if cfg.get("mode") == "standalone":
        if any(k in cfg for k in ("sentinels", "sentinel_file", "gateway_ha", "gateway_relay")):
            raise ValueError("standalone cannot use Sentinel, a quorum or a relay")
        nodes = cfg["nodes"]
        if not isinstance(nodes, list) or len(nodes) != 1:
            raise ValueError("standalone requires exactly one local Redis")
        host, port = endpoint(nodes[0])
        if (host != "127.0.0.1" or not 0 < port < 65536
                or endpoint(cfg["listen"])[1] == port):
            raise ValueError("use loopback Redis and a separate gateway port")
        return cfg
    for key in ("nodes", "sentinels"):
        peers = cfg[key]
        if len(peers) != 3 or len(set(peers)) != 3:
            raise ValueError(f"need three distinct {key}")
    return cfg


def secret(cfg, name):
    path = cfg.get(name + "_file")
    if not path:
        return b""
    value = Path(path).read_bytes().rstrip(b"\r\n")
    if not value:
        raise ValueError("empty secret")
    return value


def endpoint(addr):
    host, port = addr.rsplit(":", 1)
    return host, int(port)


def pairs(items):
    return dict(zip(items[::2], items[1::2], strict=True))


class Connection:
    def __init__(self, address, password=b"", timeout=5):
        self.address = address
        self.sock = socket.create_connection(endpoint(address), timeout)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.stream = self.sock.makefile("rb")
        try:
            if password:
                self.call(b"AUTH", password)
        except BaseException:
            self.close()
            raise

    def close(self):
        self.stream.close()
        self.sock.close()

    def pipeline(self, commands):
        self.sock.sendall(b"".join(map(encode, commands)))
        return [receive(self.stream) for _ in commands]

    def call(self, *args):
        reply = self.pipeline([args])[0]
        if isinstance(reply, Error):
            raise Unavailable(f"{args[0].decode()} rejected")
        return reply

    def info(self, section):
        return dict(row.split(b":", 1) for row in
                    self.call(b"INFO", section).splitlines() if b":" in row)

    def check(self, role, standalone=False):
        if self.call(b"ROLE")[0] != role:
            raise Unavailable("unexpected Redis role")
        expected = {b"appendonly": b"yes", b"appendfsync": b"always",
                    b"no-appendfsync-on-rewrite": b"no", b"maxmemory-policy": b"noeviction",
                    b"min-replicas-to-write": b"1", b"min-replicas-max-lag": b"5"}
        if standalone:
            expected.update({b"min-replicas-to-write": b"0", b"aof-load-truncated": b"no",
                             b"stop-writes-on-bgsave-error": b"yes"})
            del expected[b"min-replicas-max-lag"]
        settings = pairs(self.call(b"CONFIG", b"GET", *expected))
        state = self.info(b"persistence")
        if standalone and state[b"rdb_last_bgsave_status"] != b"ok":
            raise Unavailable("snapshot failure")
        if (settings != expected or state[b"loading"] != b"0"
                or state[b"aof_enabled"] != b"1" or state[b"aof_last_write_status"] != b"ok"):
            raise Unavailable("persistence check failed")


def election(cfg):
    votes = collections.Counter()
    for address in cfg["sentinels"]:
        try:
            with contextlib.closing(Connection(address, secret(cfg, "sentinel"), .45)) as s:
                name = cfg["volume"].encode()
                s.call(b"SENTINEL", b"CKQUORUM", name)
                node = pairs(s.call(b"SENTINEL", b"MASTER", name))
                if int(node[b"num-slaves"]) < 1:
                    continue
                addr = (node[b"ip"] + b":" + node[b"port"]).decode()
                if addr in cfg["nodes"] and node[b"flags"] == b"master":
                    votes[(int(node[b"config-epoch"]), addr)] += 1
        except (OSError, EOFError, Unavailable):
            continue
    if not votes or votes.most_common(1)[0][1] < 2:
        raise Unavailable("no Sentinel majority")
    return votes.most_common(1)[0][0]


@contextlib.contextmanager
def exclusive(path):
    with path.open("a+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def publish(path, data):
    """Replace on one filesystem, syncing both file and parent directory."""
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as out:
        out.write(data)
        out.flush()
        os.fsync(out.fileno())
    os.replace(out.name, path)
    with contextlib.ExitStack() as stack:
        fd = os.open(path.parent, os.O_DIRECTORY)
        stack.callback(os.close, fd)
        os.fsync(fd)
