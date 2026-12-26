"""Isolated Redis, Sentinel, etcd and gateway relay drill. No host services."""
import contextlib
import json
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from gateway import OFFLINE, Gate, Relay, disconnect_probe
from gateway_quorum import LostLeadership, Quorum
from ha_common import Connection, Unavailable, election, endpoint
from test_ha import HERE, Lab, eventually


def addresses(count):
    result = []
    with contextlib.ExitStack() as stack:
        for _ in range(count):
            sock = stack.enter_context(socket.socket())
            sock.bind(("127.0.0.1", 0))
            result.append("127.0.0.1:%d" % sock.getsockname()[1])
    return result


class GatewayLab(Lab):
    def __init__(self, root):
        super().__init__(root)
        ports = addresses(9)
        self.front, self.routes = ports[0], ports[1:3]
        self.clients = ["http://" + addr for addr in ports[3:6]]
        self.peers = ["http://" + addr for addr in ports[6:]]
        self.files = []

    def binary(self, name, *args):
        with (self.root / (name + ".log")).open("ab") as log:
            self.processes[name] = subprocess.Popen(args, stdout=log, stderr=log)

    def etcd(self, index):
        name = "q%d" % index
        self.binary(name, "etcd", "--name", name, "--data-dir", self.root / name,
                    "--listen-client-urls", self.clients[index],
                    "--advertise-client-urls", self.clients[index],
                    "--listen-peer-urls", self.peers[index],
                    "--initial-advertise-peer-urls", self.peers[index],
                    "--initial-cluster", ",".join("q%d=%s" % pair
                                                 for pair in enumerate(self.peers)))

    def prepare(self, fresh=False):
        for i in range(3):
            self.etcd(i)
        if fresh:
            self.launch_nodes()
        else:
            self.launch()
            self.stop("gateway")
        self.cfg["gateway_ha"] = dict(endpoints=self.clients, lease_seconds=5)
        for i, route in enumerate(self.routes):
            local = self.root if i == 0 else self.root / "standby"
            local.mkdir(exist_ok=True)
            path = local / "ha.json"
            path.write_text(json.dumps(dict(self.cfg, listen=route, state=str(local))))
            self.files.append(path)
        subprocess.run([sys.executable, HERE / "gateway.py", self.files[0],
                        "--init" if fresh else "--import-witness"], timeout=35, check=True)

    def candidate(self, index):
        self.start("g%d" % index, HERE / "gateway.py", self.files[index])

    def proxy(self):
        cfg = self.root / "relay.json"
        cfg.write_text(json.dumps(dict(self.cfg, listen=self.front,
                                       gateway_relay=self.routes)))
        self.start("proxy", HERE / "gateway.py", cfg, "--relay")

    def running(self, index):
        try:
            with socket.create_connection(endpoint(self.routes[index]), timeout=.4):
                return True
        except OSError:
            return False

    def active(self):
        live = [i for i in range(2) if self.running(i)]
        if len(live) != 1:
            return None
        return "g%d" % live[0]

    def front_ready(self):
        with contextlib.closing(Connection(self.front, timeout=1.5)) as c:
            return c.call(b"PING") == b"PONG"


class GatewayTests(unittest.TestCase):
    def setUp(self):
        if not shutil.which("etcd"):
            self.fail("install etcd for the isolated gateway suite")
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.lab = GatewayLab(Path(directory.name))
        self.addCleanup(self.lab.close)

    def test_crash_pause_and_quorum_loss(self):
        lab = self.lab
        lab.prepare()
        lab.candidate(0)
        lab.candidate(1)
        lab.proxy()
        leader = eventually(lab.active)
        eventually(lab.front_ready)
        with contextlib.closing(Connection(lab.front)) as c:
            self.assertEqual(c.call(b"HSET", b"flock:7", b"owner", b"W"), 1)
            self.assertEqual(c.call(b"SET", b"file", b"committed"), b"OK")
            for n in range(1, 33):
                self.assertEqual(c.call(b"INCR", b"sequence"), n)
        persistent = Connection(lab.front, timeout=40)
        self.addCleanup(persistent.close)
        self.assertEqual(persistent.call(b"GET", b"sequence"), b"32")
        lab.stop(leader, abrupt=True)
        self.assertEqual(persistent.call(b"GET", b"sequence"), b"32")
        peer = eventually(lab.active)
        self.assertNotEqual(leader, peer)
        eventually(lab.front_ready)
        with contextlib.closing(Connection(lab.front)) as c:
            self.assertEqual(c.call(b"INCR", b"sequence"), 33)
            self.assertEqual(c.call(b"GET", b"file"), b"committed")
            self.assertEqual(c.call(b"HSETNX", b"flock:7", b"owner", b"other"), 0)
        lab.candidate(int(leader[1]))
        time.sleep(1)
        self.assertEqual(lab.active(), peer)
        # A paused old process can retain a listening socket. The relay
        # must verify ownership and existing sessions must not resume writes.
        old = Connection(lab.routes[int(peer[1])], timeout=3)
        self.addCleanup(old.close)
        self.assertEqual(old.call(b"PING"), b"PONG")
        proc = lab.processes[peer]
        proc.send_signal(signal.SIGSTOP)
        try:
            self.assertEqual(persistent.call(b"GET", b"sequence"), b"33")
            eventually(lambda: lab.running(int(leader[1])))
            eventually(lab.front_ready)
            with contextlib.closing(Connection(lab.front)) as c:
                self.assertEqual(c.call(b"INCR", b"sequence"), 34)
        finally:
            proc.send_signal(signal.SIGCONT)
        with self.assertRaises((OSError, EOFError, Unavailable)):
            old.call(b"INCR", b"sequence")
        eventually(lambda: proc.poll() is not None)
        with contextlib.closing(Connection(lab.front)) as c:
            self.assertEqual(c.call(b"GET", b"sequence"), b"34")
            self.assertEqual(c.call(b"HGET", b"flock:7", b"owner"), b"W")
        lab.stop("q0", abrupt=True)
        lab.stop("q1", abrupt=True)
        eventually(lambda: not any(lab.running(i) for i in range(2)), 18)
        with self.assertRaises((OSError, EOFError, Unavailable)):
            with contextlib.closing(Connection(lab.front, timeout=3)) as c:
                c.call(b"INCR", b"sequence")
        lab.stop("g0")
        lab.stop("g1")
        lab.etcd(0)
        lab.etcd(1)
        lab.candidate(0)
        eventually(lab.front_ready)
        with contextlib.closing(Connection(lab.front)) as c:
            self.assertEqual(c.call(b"GET", b"sequence"), b"34")
            self.assertEqual(c.call(b"HGET", b"flock:7", b"owner"), b"W")
            self.assertEqual(c.call(b"HDEL", b"flock:7", b"owner"), 1)
            self.assertEqual(c.call(b"HSETNX", b"flock:7", b"owner", b"new"), 1)

    def test_simultaneous_gateway_and_redis_loss(self):
        lab = self.lab
        lab.prepare(fresh=True)
        lab.candidate(0)
        lab.candidate(1)
        lab.proxy()
        leader = eventually(lab.active)
        eventually(lab.front_ready)
        with contextlib.closing(Connection(lab.front, timeout=45)) as c:
            self.assertEqual(c.call(b"HSET", b"flock:8", b"owner", b"W"), 1)
            self.assertEqual(c.call(b"INCR", b"sequence"), 1)
            primary = election(lab.cfg)[1]
            lab.stop(leader, abrupt=True)
            lab.stop(primary, abrupt=True)
            self.assertEqual(c.call(b"GET", b"sequence"), b"1")
            self.assertNotEqual(leader, lab.active())
            self.assertNotEqual(primary, election(lab.cfg)[1])
            self.assertEqual(c.call(b"HSETNX", b"flock:8", b"owner", b"other"), 0)
            self.assertEqual(c.call(b"INCR", b"sequence"), 2)

    def elected_gate(self):
        q = Quorum(self.lab.cfg)
        self.addCleanup(q.close)
        q.campaign(once=True)
        gate = Gate(self.lab.cfg, self.lab.root / "witness.json", quorum=q)
        self.addCleanup(gate.reset)
        gate.establish()
        return gate

    def test_inflight_writer_fenced(self):
        self.lab.prepare()
        # Model suspension *after* the durable reservation but before EXEC.
        first = self.elected_gate()
        self.assertEqual(first.apply([[b"INCR", b"n"]], False), 1)
        writer = first.conn
        send = writer.pipeline
        successors = []

        def transfer(commands):
            if commands[0][0] == b"MULTI":
                first.quorum.release()
                successors.append(self.elected_gate())
            return send(commands)

        with patch.object(writer, "pipeline", transfer):
            result = first.apply([[b"INCR", b"n"]], False)
        self.assertIsInstance(result, bytes)
        self.assertIn(b"unavailable", result)
        new = successors[0]
        self.assertEqual(new.apply([[b"GET", b"n"]], False), b"1")
        self.assertEqual(new.apply([[b"INCR", b"n"]], False), 2)
        # No stale local-file fallback even when its last marker still exists.
        local = Gate(self.lab.cfg, self.lab.root / "witness.json")
        self.addCleanup(local.reset)
        with self.assertRaisesRegex(Unavailable, "quorum gateway"):
            local.establish()

    def test_worker_lost_after_aof(self):
        self.lab.prepare(fresh=True)
        first = self.elected_gate()
        original = first.barrier
        successors = []

        def failover(c):
            original(c)
            first.quorum.release()
            successors.append(self.elected_gate())

        with patch.object(first, "barrier", failover), self.assertRaises(LostLeadership):
            first.apply([[b"INCR", b"n"]], False)
        new = successors[0]
        self.assertEqual(new.apply([[b"GET", b"n"]], False), b"1")
        self.assertEqual(new.apply([[b"INCR", b"n"]], False), 2)


class RelayTests(unittest.TestCase):
    def test_disconnect_during_route_selection_drops_unsent_mutations(self):
        relay = Relay(dict(volume="test", listen="127.0.0.1:9000",
                           gateway_relay=["127.0.0.1:9001", "127.0.0.1:9002"]), b"")
        for atomic in (False, True):
            left, right = socket.socketpair()
            with left, right:
                gone = disconnect_probe(left)
                right.sendall(b"pipelined request")
                self.assertFalse(gone())
                conn = Mock()

                def reconnect():
                    right.close()
                    relay.local.verified = time.monotonic()
                    return conn

                with patch.object(relay, "route", reconnect):
                    result = relay.apply([[b"INCR", b"sequence"]], atomic, gone)
                self.assertEqual(result, OFFLINE)
                conn.pipeline.assert_not_called()

    def test_unknown_writes_are_not_replayed(self):
        relay = Relay(dict(volume="test", listen="127.0.0.1:9000",
                           gateway_relay=["127.0.0.1:9001", "127.0.0.1:9002"]), b"")
        for atomic in (False, True):
            conn = Mock()
            conn.pipeline.side_effect = EOFError
            relay.local.verified = time.monotonic()
            with patch.object(relay, "route", return_value=conn) as route:
                self.assertEqual(relay.apply([[b"INCR", b"n"]], atomic), OFFLINE)
                route.assert_called_once()
                conn.pipeline.assert_called_once()


if __name__ == "__main__":
    unittest.main()
