"""Single-writer, durable RESP2 endpoint for trusted BrewFS mounts.

Run exactly one instance per volume. All traffic (including GC and lock probes)
must pass through it. Only the Redis primary is promoted automatically.
"""
import argparse
import hmac
import json
import logging
import os
import secrets
import socket
import socketserver
import threading
import time
from pathlib import Path

from ha_common import (
    COMMIT, LIMIT, Connection, Error, Simple, Unavailable, config, election,
    encode, endpoint, exclusive, publish, receive, secret,
)

READS = set(b"""PING GET MGET EXISTS TYPE TTL PTTL DBSIZE SCAN HGET HGETALL
    HLEN HMGET HKEYS HEXISTS HSCAN HVALS LRANGE LLEN LINDEX SCARD SISMEMBER
    SMEMBERS SSCAN ZCARD ZRANGE ZRANGEBYSCORE ZSCORE ZCOUNT ZSCAN STRLEN""".split())
MUTATIONS = set(b"""SET SETEX SETNX INCR INCRBY DECR DECRBY DEL UNLINK EXPIRE
    PEXPIRE HDEL HSET HSETNX HMSET HINCRBY LREM RPUSH LPUSH LTRIM SADD SREM
    ZADD ZREM EVAL EVALSHA""".split())
OK = Simple(b"OK")
OFFLINE = Error(b"ERR BrewFS unavailable or outcome unknown; no replay")
NETWORK = (OSError, EOFError, Unavailable, ValueError, KeyError)


class Gate:
    """Serialize across all downstream connections, including reads.

    A Redis transaction changes both data and an unpredictable commit marker.
    The local witness is on persistent storage outside the replication group.
    Only one unacknowledged marker can ever be outstanding.
    """

    def __init__(self, cfg, state, initialize=False, adopt=None):
        self.cfg, self.path = cfg, state
        self.lock = threading.Lock()
        self.conn = None
        self.valid_until = 0
        self.failed = False
        self.db = cfg.get("database", 0)
        if initialize or adopt:
            if state.exists():
                raise ValueError("witness already exists")
            self.save(None, self.token(), -1, None, adopt)
        self.state = json.loads(state.read_bytes())
        if self.state["volume"] != cfg["volume"] or self.state["database"] != self.db:
            raise ValueError("wrong volume witness")

    def token(self):
        return self.cfg["volume"] + "/" + secrets.token_hex(24)

    def save(self, stable, pending, epoch, address, adopt=None):
        record = dict(volume=self.cfg["volume"], database=self.db, adopt=adopt,
                      stable=stable, pending=pending,
                      epoch=epoch, address=address)
        # A failed fsync may leave either generation on disk. Require restart.
        self.failed = True
        publish(self.path, json.dumps(record).encode())
        self.state = record
        self.failed = False

    def reset(self):
        if self.conn:
            self.conn.close()
        self.conn = None
        self.valid_until = 0

    @staticmethod
    def barrier(conn):
        result = conn.call(b"WAITAOF", b"1", b"1", b"2500")
        if result[0] != 1 or result[1] < 1:
            raise Unavailable("AOF quorum missing")

    def establish(self):
        epoch, addr = election(self.cfg)
        s = self.state
        if epoch < s["epoch"] or (epoch == s["epoch"] and addr != s["address"]):
            raise Unavailable("Sentinel epoch regression")
        changed = addr != s["address"] or epoch != s["epoch"]
        if changed:
            self.reset()
        fresh = not self.conn
        if fresh:
            self.conn = Connection(addr, secret(self.cfg, "redis"))
            self.conn.call(b"SELECT", str(self.db).encode())
        c = self.conn
        c.check(b"master")
        repl = c.info(b"replication")
        replicas = [v for k, v in repl.items() if k.startswith(b"slave") and k[5:].isdigit()]
        if not any(b"state=online" in r for r in replicas):
            raise Unavailable("no synchronized replica")
        observed = c.call(b"GET", COMMIT)
        if s["stable"] is None:
            if s["adopt"]:
                # Offline handover only. Bind the operator's approval to one
                # concrete process, and do not take over another HA volume.
                if (c.info(b"server")[b"run_id"].decode() != s["adopt"]
                        or c.call(b"EXISTS", b"i1") != 1
                        or c.call(b"ZCARD", b"allsessions") != 0):
                    raise Unavailable("database not ready for offline adoption")
            elif observed is None and c.call(b"DBSIZE") != 0:
                raise Unavailable("initialization requires an empty DB")
            if observed is None:
                observed = s["pending"].encode()
                if c.call(b"SET", COMMIT, observed, b"NX") != OK:
                    raise Unavailable("bootstrap conflict")
        if not observed or observed.decode() not in (s["stable"], s["pending"]):
            raise Unavailable("missing or divergent commit marker")
        if fresh or changed or s["pending"]:
            # No client has received a reply for pending. The new primary
            # may have applied all or none of that transaction. Never replay it.
            # Re-establish the marker's durability on this connection.
            if c.call(b"SET", COMMIT, observed, b"XX") != OK:
                raise Unavailable("missing volume")
            self.barrier(c)
            if election(self.cfg) != (epoch, addr):
                raise Unavailable("election still in progress")
            self.save(observed.decode(), None, epoch, addr)
            logging.info("volume %s ready at Sentinel epoch %d", self.cfg["volume"], epoch)
        self.valid_until = time.monotonic() + .5

    def ready(self):
        # A failing read probe is repeatable. A client mutation is not.
        deadline = time.monotonic() + 25
        while not self.failed:
            try:
                if time.monotonic() >= self.valid_until:
                    self.establish()
                return
            except NETWORK:
                self.reset()
                if time.monotonic() >= deadline:
                    break
                time.sleep(.25)
        raise Unavailable("not ready")

    def apply(self, batch, atomic):
        with self.lock:
            try:
                # The old primary may have disappeared between health probes.
                # Retry a read or the preflight only, before sending any mutation.
                for attempt in range(2):
                    self.ready()
                    c, s = self.conn, self.state
                    try:
                        if not atomic and batch[0][0] in READS | {b"SCRIPT"}:
                            return c.pipeline(batch)[0]
                        watch, current = c.pipeline([(b"WATCH", COMMIT), (b"GET", COMMIT)])
                        if watch != OK or current != s["stable"].encode():
                            raise Unavailable("volume changed during transaction")
                        break
                    except NETWORK:
                        self.reset()
                        if attempt:
                            raise
                token = self.token()
                self.save(s["stable"], token, s["epoch"], s["address"])
                commands = [(b"MULTI",), *batch, (b"SET", COMMIT, token.encode()), (b"EXEC",)]
                replies = c.pipeline(commands)
                values = replies[-1]
                if (replies[0] != OK or any(r != b"QUEUED" for r in replies[1:-1])
                        or not isinstance(values, list) or len(values) != len(batch) + 1
                        or values[-1] != OK):
                    raise Unavailable("unconfirmed transaction")
                try:
                    self.barrier(c)
                except NETWORK:
                    # EXEC returned but replication confirmation was interrupted.
                    # Accept the original result only if a newly certified primary
                    # proves this exact transaction survived. Never send it again.
                    self.reset()
                    self.ready()
                    if self.state["stable"] != token:
                        raise Unavailable("transaction outcome unknown")
                else:
                    self.save(token, None, s["epoch"], s["address"])
                return values[:-1] if atomic else values[0]
            except NETWORK as err:
                self.reset()
                logging.warning("volume paused (%s), no mutation replayed", type(err).__name__)
                return OFFLINE


class Client(socketserver.StreamRequestHandler):
    def handle(self):
        self.connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        auth = self.server.password
        selected = self.server.gate.db == 0
        batch = None
        remaining = LIMIT
        while True:
            try:
                req = receive(self.rfile)
                if not req or not isinstance(req, list) or not all(isinstance(a, bytes) for a in req):
                    return
                cmd = req[0] = req[0].upper()
                if cmd == b"AUTH" and len(req) in (2, 3) and batch is None:
                    if not hmac.compare_digest(self.server.password, req[-1]):
                        self.wfile.write(encode(Error(b"WRONGPASS invalid credentials")))
                        return
                    auth = b""
                    reply = OK
                elif auth:
                    reply = Error(b"NOAUTH authentication required")
                elif cmd == b"SELECT" and batch is None:
                    if req[1:] != [str(self.server.gate.db).encode()]:
                        self.wfile.write(encode(Error(b"ERR wrong volume DB")))
                        return
                    selected = True
                    reply = OK
                elif cmd == b"CLIENT" and req[1:2] in ([b"SETINFO"], [b"SETNAME"]) and batch is None:
                    reply = OK
                elif not selected:
                    reply = Error(b"ERR SELECT the configured volume DB first")
                elif cmd == b"MULTI" and batch is None:
                    batch, remaining = [], LIMIT
                    reply = OK
                elif cmd == b"EXEC" and batch is not None:
                    reply = self.server.gate.apply(batch, True)
                    batch = None
                elif cmd == b"DISCARD" and batch is not None:
                    batch = None
                    reply = OK
                elif (cmd in READS or cmd in MUTATIONS
                      or (cmd == b"SCRIPT" and len(req) == 3 and req[1].upper() == b"LOAD"
                          and batch is None)) and (COMMIT not in req or cmd in (b"EVAL", b"EVALSHA")):
                    if batch is None:
                        reply = self.server.gate.apply([req], False)
                    else:
                        remaining -= sum(map(len, req)) + 16
                        if remaining < 0 or len(batch) >= 65536:
                            return
                        batch.append(req)
                        reply = Simple(b"QUEUED")
                else:
                    self.wfile.write(encode(Error(b"ERR unsupported BrewFS command")))
                    if batch is not None:
                        return
                    continue
                self.wfile.write(encode(reply))
            except (EOFError, OSError, ValueError):
                return


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True
    request_queue_size = 128


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("config")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--init", action="store_true", help="initialize an empty volume once")
    mode.add_argument("--adopt", metavar="RUN_ID", help="enroll a quiescent unmarked volume once")
    args = parser.parse_args()
    cfg = config(args.config)
    os.umask(0o077)
    addr = endpoint(cfg["listen"])
    password = secret(cfg, "client")
    if addr[0] != "127.0.0.1" and not password:
        raise ValueError("non-loopback listener requires a client_file")
    root = Path(cfg["state"])
    with exclusive(root / "gateway.lock"):
        gate = Gate(cfg, root / "witness.json", args.init, args.adopt)
        gate.ready()
        if args.init or args.adopt:
            gate.reset()
            return
        with Server(addr, Client) as service:
            service.gate = gate
            service.password = password
            service.serve_forever()


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO)
    main()
