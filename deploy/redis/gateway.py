"""Single-writer, durable RESP2 endpoint for trusted BrewFS mounts.

One active instance per volume. Optional gateway_ha uses a quorum witness
and Redis transaction fencing. All mounts, GC and lock probes use this path.
"""
import argparse
import hmac
import json
import logging
import os
import secrets
import select
import socket
import socketserver
import threading
import time
from pathlib import Path

from gateway_quorum import LostLeadership, Quorum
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
# Redis SCRIPT LOAD identifier for LOOKUP_WITH_ATTR_LUA. Other versions
# safely fall back to the normal mutation path. Redis enforces read-only
# execution even if this identifier is ever mapped to a different script.
ATTR_LOOKUP = b"bafa71a95514a8c4c06b1981aef3212ce99bd759"
FENCE = b"__brewfs:ha:gateway"
OK = Simple(b"OK")
OFFLINE = Error(b"ERR BrewFS unavailable or outcome unknown; no replay")
NETWORK = (OSError, EOFError, Unavailable, ValueError, KeyError)


def disconnect_probe(sock):
    # A client can pipeline its next request. Only FIN/HUP/ERR, never ordinary
    # readability, indicates that it has gone away during a recovery wait.
    poll = select.poll()
    poll.register(sock, select.POLLRDHUP)
    return lambda: bool(poll.poll(0))


class Gate:
    """Serialize across all downstream connections, including reads.

    A Redis transaction changes both data and an unpredictable commit marker.
    The local or quorum witness persists outside the replication group.
    Only one unacknowledged marker can ever be outstanding.
    """

    def __init__(self, cfg, state, initialize=False, adopt=None, quorum=None, migrate=False):
        self.single = cfg.get("mode") == "standalone"
        self.quorum = quorum
        self.cfg, self.path = cfg, state
        self.lock = threading.Lock()
        self.conn = None
        self.valid_until = 0
        self.failed = False
        self.db = cfg.get("database", 0)
        if initialize or adopt:
            if state.exists() or (quorum and quorum.current is not None):
                raise ValueError("witness already exists")
            self.save(None, self.token(), -1, None, adopt)
        if migrate and (not quorum or quorum.current is not None):
            raise ValueError("import requires an empty quorum witness")
        raw = state.read_bytes() if not quorum or migrate else quorum.current
        if raw is None:
            raise ValueError("missing quorum witness; enroll this volume offline")
        self.state = json.loads(raw)
        if self.state.get("mode", "sentinel") != cfg.get("mode", "sentinel"):
            raise ValueError("wrong witness mode; do not change deployment mode in place")
        if self.single and self.state["stable"]:
            # A stopped process might already have executed the reserved write.
            # Accept only the last confirmed marker or this exact successor.
            self.state["pending"] = self.state.pop("reserved")
        if migrate and (not self.state["stable"] or self.state["pending"]):
            raise ValueError("resolve the local witness before importing it")
        if self.state["volume"] != cfg["volume"] or self.state["database"] != self.db:
            raise ValueError("wrong volume witness")

    def token(self):
        prefix = "/standalone/" if self.single else "/"
        return self.cfg["volume"] + prefix + secrets.token_hex(24)

    def save(self, stable, pending, epoch, address, adopt=None):
        record = dict(volume=self.cfg["volume"], database=self.db, adopt=adopt,
                      stable=stable, pending=pending,
                      epoch=epoch, address=address)
        if self.single:
            record["mode"] = "standalone"
            if stable:
                # The local gateway serializes mutations. Reserve the next
                # marker in this same fsync instead of writing twice per request.
                record["reserved"] = self.token()
        # A failed fsync may leave either generation on disk. Require restart.
        self.failed = True
        data = json.dumps(record).encode()
        if self.quorum:
            self.quorum.check(data)
        else:
            publish(self.path, data)
        self.state = record
        self.failed = False

    def reset(self):
        if self.conn:
            self.conn.close()
        self.conn = None
        self.valid_until = 0

    def barrier(self, conn):
        replicas = 0 if self.single else 1
        result = conn.call(b"WAITAOF", b"1", str(replicas).encode(), b"2500")
        if result[0] != 1 or result[1] < replicas:
            raise Unavailable("AOF confirmation missing")

    def establish(self):
        epoch, addr = (0, self.cfg["nodes"][0]) if self.single else election(self.cfg)
        s = self.state
        if epoch < s["epoch"] or (epoch == s["epoch"] and addr != s["address"]):
            raise Unavailable("fixed Redis address changed" if self.single else "Sentinel epoch regression")
        changed = addr != s["address"] or epoch != s["epoch"]
        if changed:
            self.reset()
        fresh = not self.conn
        if fresh:
            self.conn = Connection(addr, secret(self.cfg, "redis"))
            self.conn.call(b"SELECT", str(self.db).encode())
        c = self.conn
        c.check(b"master", standalone=self.single)
        if not self.single:
            repl = c.info(b"replication")
            replicas = [v for k, v in repl.items() if k.startswith(b"slave") and k[5:].isdigit()]
            if not any(b"state=online" in r for r in replicas):
                raise Unavailable("no synchronized replica")
        certify = fresh or changed or s["pending"]
        if certify:
            # The ownership check must come AFTER WATCH. If an old process
            # resumes between that check and EXEC, the new term aborts its EXEC.
            c.call(b"WATCH", COMMIT, FENCE)
        observed, owner = c.call(b"MGET", COMMIT, FENCE)
        if not self.quorum and owner is not None:
            raise Unavailable("volume requires quorum gateway")
        if self.quorum and owner is not None and not owner.startswith(self.quorum.prefix):
            raise LostLeadership("Redis belongs to a different etcd cluster")
        if self.quorum and not certify and owner != self.quorum.fence:
            raise LostLeadership("Redis gateway term changed")
        bootstrap = observed is None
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
        if not observed or observed.decode() not in (s["stable"], s["pending"]):
            raise Unavailable("missing or divergent commit marker")
        if certify:
            # Re-certify stable or the single pending marker without replacing
            # an intervening transaction. Fence all older watched writers.
            commands = [(b"SET", COMMIT, observed, b"NX" if bootstrap else b"XX")]
            if self.quorum:
                if self.quorum.current is None:
                    # Offline import only. Keep the settled history in etcd
                    # before fencing, even if the importing process crashes.
                    if owner is not None or c.call(b"ZCARD", b"allsessions") != 0:
                        raise LostLeadership("import requires a quiescent single gateway volume")
                    self.quorum.check(json.dumps(s).encode())
                else:
                    self.quorum.check()
                commands.append((b"SET", FENCE, self.quorum.fence))
            replies = c.pipeline([(b"MULTI",), *commands, (b"EXEC",)])
            if replies[-1] != [OK] * len(commands):
                raise Unavailable("concurrent change during certification")
            self.barrier(c)
            if not self.single and election(self.cfg) != (epoch, addr):
                raise Unavailable("election still in progress")
            self.save(observed.decode(), None, epoch, addr)
            if self.single:
                logging.info("standalone volume %s ready", self.cfg["volume"])
            else:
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
        if self.quorum:
            self.quorum.stopped.set()
        raise Unavailable("not ready")

    def apply(self, batch, atomic, disconnected=None):
        with self.lock:
            try:
                # The old primary may have disappeared between health probes.
                # Retry a read or the preflight only, before sending any mutation.
                for attempt in range(2):
                    self.ready()
                    c, s = self.conn, self.state
                    try:
                        if (self.single and not atomic and batch[0][0] == b"EVALSHA"
                                and len(batch[0]) > 1 and batch[0][1] == ATTR_LOOKUP):
                            # Attribute lookup is frequent during directory
                            # traversal. Never elevate an arbitrary client script.
                            return c.pipeline([(b"EVALSHA_RO", *batch[0][1:])])[0]
                        if not atomic and batch[0][0] in READS | {b"SCRIPT"}:
                            result = c.pipeline(batch)[0]
                            if self.quorum:
                                self.quorum.check()
                            return result
                        watch, current = c.pipeline([(b"WATCH", COMMIT, FENCE),
                                                     (b"MGET", COMMIT, FENCE)])
                        owner = self.quorum.fence if self.quorum else None
                        if watch != OK or current != [s["stable"].encode(), owner]:
                            raise Unavailable("volume changed during transaction")
                        break
                    except NETWORK:
                        self.reset()
                        if attempt:
                            raise
                if self.single:
                    token = s.pop("reserved")
                    s["pending"] = token
                else:
                    token = self.token()
                    self.save(s["stable"], token, s["epoch"], s["address"])
                commands = [(b"MULTI",), *batch, (b"SET", COMMIT, token.encode()), (b"EXEC",)]
                if disconnected and disconnected():
                    # Drop WATCH and reconcile the pending marker on reconnect.
                    self.reset()
                    return OFFLINE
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


class Relay:
    """Preserve downstream RESP sessions across changes of the active host.

    MULTI is buffered by Client, so a clean upstream can serve each request.
    Losing an EXEC or other mutation reply is not grounds for resubmission.
    """

    quorum = None

    def __init__(self, cfg, password):
        self.db = cfg.get("database", 0)
        self.volume = cfg["volume"].encode()
        self.routes = cfg["gateway_relay"]
        single = cfg.get("mode") == "standalone-relay"
        self.probe = b"BREWFS.STANDALONE" if single else b"BREWFS.ROUTE"
        count = 1 if single else 2
        if (not isinstance(self.routes, list) or len(self.routes) != count
                or len(set(self.routes)) != count or cfg["listen"] in self.routes):
            raise ValueError(f"gateway_relay needs {count} distinct gateway address(es)")
        for address in self.routes:
            host, port = endpoint(address)
            if not host or not 0 < port < 65536 or (not password and host != "127.0.0.1"):
                raise ValueError("require a client_file for non-loopback upstreams")
        self.password = password
        self.local = threading.local()

    def reset(self):
        conn = getattr(self.local, "conn", None)
        if conn:
            conn.close()
            self.local.conn = None

    def route(self):
        conn = getattr(self.local, "conn", None)
        if conn:
            # One request in flight per client. Readability between completed
            # requests means EOF, a reset, or unsolicited bytes. Discard it
            # before attempting even the first byte of a mutation.
            poll = select.poll()
            poll.register(conn.sock, select.POLLIN)
            if not poll.poll(0):
                return conn
            self.reset()
        for address in self.routes:
            try:
                conn = Connection(address, self.password, timeout=1)
                self.local.conn = conn
                if self.db:
                    conn.call(b"SELECT", str(self.db).encode())
                if conn.call(self.probe, self.volume) != b"PONG":
                    raise Unavailable("gateway not certified")
                self.local.verified = time.monotonic()
                return conn
            except NETWORK:
                self.reset()
        raise Unavailable("no certified gateway")

    def apply(self, batch, atomic, disconnected=None):
        deadline = time.monotonic() + 25
        read_only = not atomic and batch[0][0] in READS
        while time.monotonic() < deadline:
            if disconnected and disconnected():
                return OFFLINE
            try:
                conn = self.route()
                # A stopped process can keep a TCP connection open. Check an
                # idle route before sending a mutation, never after a lost reply.
                if not read_only and time.monotonic() - self.local.verified >= .5:
                    conn.sock.settimeout(2)
                    if conn.call(self.probe, self.volume) != b"PONG":
                        raise Unavailable("gateway not certified")
                conn.sock.settimeout(4 if read_only else 40)
            except NETWORK:
                self.reset()
                time.sleep(.2)
                continue
            # A connect or idle-route verification may have outlived the
            # caller's timeout. Never dispatch a queued write after that FIN.
            if not read_only and disconnected and disconnected():
                return OFFLINE
            try:
                if atomic:
                    reply = conn.pipeline([(b"MULTI",), *batch, (b"EXEC",)])[-1]
                else:
                    reply = conn.pipeline(batch)[0]
                self.local.verified = time.monotonic()
                return reply
            except NETWORK:
                self.reset()
                if not read_only:
                    logging.warning("upstream lost during %s, outcome unknown; no replay",
                                    "EXEC" if atomic else batch[0][0].decode())
                    return OFFLINE
        return OFFLINE


class Client(socketserver.StreamRequestHandler):
    def finish(self):
        if isinstance(self.server.gate, Relay):
            self.server.gate.reset()
        super().finish()

    def handle(self):
        self.connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        auth = self.server.password
        disconnected = disconnect_probe(self.connection)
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
                elif (batch is None and isinstance(self.server.gate, Gate)
                      and ((cmd == b"BREWFS.ROUTE" and self.server.gate.quorum)
                           or (cmd == b"BREWFS.STANDALONE" and self.server.gate.single))
                      and req[1:] == [self.server.gate.cfg["volume"].encode()]):
                    reply = self.server.gate.apply([[b"PING"]], False)
                elif cmd == b"MULTI" and batch is None:
                    batch, remaining = [], LIMIT
                    reply = OK
                elif cmd == b"EXEC" and batch is not None:
                    reply = self.server.gate.apply(batch, True, disconnected)
                    batch = None
                elif cmd == b"DISCARD" and batch is not None:
                    batch = None
                    reply = OK
                elif (cmd in READS or cmd in MUTATIONS
                      or (cmd == b"SCRIPT" and len(req) == 3 and req[1].upper() == b"LOAD"
                          and batch is None)) and FENCE not in req and (
                              COMMIT not in req or cmd in (b"EVAL", b"EVALSHA")):
                    if batch is None:
                        reply = self.server.gate.apply([req], False, disconnected)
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
            except LostLeadership:
                self.server.gate.quorum.stopped.set()
                return
            except (EOFError, OSError, ValueError):
                return


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True
    request_queue_size = 128
    probe_at = 0

    def service_actions(self):
        # Yield leadership if this host alone has lost its Redis route.
        # An active request already owns the connection and has its own timeout.
        q = self.gate.quorum
        if isinstance(self.gate, Gate) and self.gate.single and self.gate.failed:
            # save() also marks an ordinary fsync in progress. Only abort
            # when publication actually failed and the writer released its lock.
            if self.gate.lock.acquire(False):
                try:
                    if self.gate.failed:
                        raise Unavailable("standalone witness sync failed; restart required")
                finally:
                    self.gate.lock.release()
        if not q:
            return
        if q.stopped.is_set():
            raise LostLeadership("gateway withdrawn")
        if time.monotonic() < self.probe_at or not self.gate.lock.acquire(False):
            return
        try:
            self.probe_at = time.monotonic() + 2
            self.gate.ready()
        finally:
            self.gate.lock.release()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("config")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--init", action="store_true", help="initialize an empty volume once")
    mode.add_argument("--adopt", metavar="RUN_ID", help="enroll a quiescent unmarked volume once")
    mode.add_argument("--relay", action="store_true",
                      help="provide a stable client endpoint for a standalone gateway or HA pair")
    mode.add_argument("--import-witness", action="store_true",
                      help="offline migration of a settled local witness to etcd")
    args = parser.parse_args()
    cfg = config(args.config)
    os.umask(0o077)
    addr = endpoint(cfg["listen"])
    password = secret(cfg, "client")
    if addr[0] != "127.0.0.1" and not password:
        raise ValueError("non-loopback listener requires a client_file")
    if args.relay:
        if "gateway_relay" not in cfg:
            raise ValueError("--relay needs a dedicated relay configuration")
        with Server(addr, Client) as service:
            service.gate = Relay(cfg, password)
            service.password = password
            service.serve_forever()
        return
    if "gateway_relay" in cfg:
        raise ValueError("relay configuration requires --relay")
    root = Path(cfg["state"])
    with exclusive(root / "gateway.lock"):
        offline = args.init or args.adopt or args.import_witness
        quorum = Quorum(cfg) if "gateway_ha" in cfg else None
        try:
            if quorum:
                quorum.campaign(once=offline)
                threading.Thread(target=quorum.maintain, daemon=True).start()
            gate = Gate(cfg, root / "witness.json", args.init, args.adopt,
                        quorum, args.import_witness)
            gate.ready()
            if offline:
                gate.reset()
                if quorum:
                    quorum.release()
                return
            if quorum:
                quorum.check()
            with Server(addr, Client) as service:
                service.gate = gate
                service.password = password
                service.serve_forever(poll_interval=.25)
        except LostLeadership as err:
            raise SystemExit(str(err)) from err
        finally:
            if quorum:
                quorum.close()


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO)
    main()
