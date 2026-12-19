"""Integration drill using only local processes, ephemeral ports and temp dirs."""
import contextlib
import json
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

from ha_common import COMMIT, Connection, Error, Unavailable, election, endpoint, secret

HERE = Path(__file__).resolve().parent


def eventually(check, seconds=45):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        try:
            result = check()
            if result:
                return result
        except (Unavailable, EOFError, OSError):
            pass
        time.sleep(.2)
    raise AssertionError("condition did not converge")


class Lab:
    def __init__(self, root, frontend=None):
        self.root = root
        self.processes = {}
        with contextlib.ExitStack() as stack:
            addresses = []
            for _ in range(7):
                sock = stack.enter_context(socket.socket())
                sock.bind(("127.0.0.1", 0))
                addresses.append("127.0.0.1:%s" % sock.getsockname()[1])
        self.cfg = dict(nodes=addresses[:3], sentinels=addresses[3:6],
                        volume="brewfs-test", listen=frontend or addresses[6],
                        state=str(root), memory_bytes=134217728, down_ms=2500,
                        archive_dir=str(root / "archives"))
        (root / "archives").mkdir()
        for name in ["redis", "sentinel", "encryption", "signing"]:
            (root / name).write_text(secrets.token_hex(24))
            self.cfg[name + "_file"] = str(root / name)
        self.path = root / "config.json"
        self.path.write_text(json.dumps(self.cfg))

    def start(self, name, *args):
        with (self.root / (name + ".log")).open("ab") as log:
            self.processes[name] = subprocess.Popen(
                [sys.executable, *args], stdout=log, stderr=log)

    def stop(self, name, abrupt=False):
        p = self.processes.pop(name)
        if abrupt:
            p.kill()
        else:
            p.terminate()
        try:
            p.wait(timeout=3)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()

    def node(self, kind, index, new=True):
        name = self.cfg[kind][index]
        folder = self.root / name
        if new:
            folder.mkdir()
        self.start(name, HERE / "node.py", self.path, kind, str(index), folder,
                   *(["--bootstrap"] if new else []))

    def connect(self, address=None):
        if address:
            return Connection(address, secret(self.cfg, "redis"))
        return Connection(self.cfg["listen"], timeout=42)

    def gateway(self):
        self.start("gateway", HERE / "gateway.py", self.path)
        def ready():
            with contextlib.closing(self.connect()) as c:
                return c.call(b"PING") == b"PONG"
        eventually(ready, 32)

    def launch_nodes(self):
        for kind in ["nodes", "sentinels"]:
            for i in range(3):
                self.node(kind, i)
        def ready():
            if election(self.cfg)[1] != self.cfg["nodes"][0]:
                return False
            with contextlib.closing(self.connect(self.cfg["nodes"][0])) as c:
                return c.info(b"replication")[b"connected_slaves"] == b"2"
        eventually(ready)

    def launch(self):
        self.launch_nodes()
        subprocess.run([sys.executable, HERE / "gateway.py", self.path, "--init"],
                       timeout=40, check=True)
        self.gateway()

    def close(self):
        for name in reversed(list(self.processes)):
            self.stop(name)


class TestHA(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.lab = Lab(Path(directory.name))
        self.addCleanup(self.lab.close)
        self.lab.launch()

    def test_archive(self):
        lab = self.lab
        def backup(*args):
            return subprocess.check_output([sys.executable, HERE / "archive.py",
                                            lab.path, *args], timeout=60).decode().strip()

        with contextlib.closing(lab.connect()) as c:
            c.call(b"SET", b"revision", b"first")
            key = backup()
            first_manifest = (lab.root / "archives" / (key + ".json")).read_bytes()
            self.assertTrue((lab.root / "archive.lock").is_file())
            self.assertEqual((lab.root / "last-archive.json").read_bytes(), first_manifest)

            # Splitting the backup account from the gateway must leave its old marker alone.
            archive_state = lab.root / "backup-state"
            archive_state.mkdir(mode=0o700)
            lab.cfg["archive_state"] = str(archive_state)
            lab.path.write_text(json.dumps(lab.cfg))
            c.call(b"SET", b"revision", b"second")
            latest = backup()
            self.assertNotEqual(key, latest)
            self.assertTrue((archive_state / "archive.lock").is_file())
            self.assertEqual((archive_state / "last-archive.json").read_bytes(),
                             (lab.root / "archives" / (latest + ".json")).read_bytes())
            self.assertEqual((lab.root / "last-archive.json").read_bytes(), first_manifest)
            blob = lab.root / "archives" / (key + ".gpg")
            output = lab.root / "dump.rdb"
            backup("--restore", key, "--output", output)
            # A separate socket-only Redis must load the earlier point.
            sock = str(lab.root / "restored.sock")
            proc = subprocess.Popen(
                ["redis-server", "--port", "0", "--unixsocket", sock, "--dir",
                 lab.root, "--appendonly", "no", "--save", ""], stdout=subprocess.DEVNULL)
            try:
                eventually(lambda: os.path.exists(sock))
                self.assertEqual(subprocess.check_output(
                    ["redis-cli", "--raw", "-s", sock, "GET", "revision"]), b"first\n")
            finally:
                proc.terminate()
                proc.wait(timeout=5)
            self.assertEqual(c.call(b"GET", b"revision"), b"second")
            with blob.open("ab") as f:
                f.write(b"bad")
            bad = lab.root / "invalid.rdb"
            with self.assertRaises(subprocess.CalledProcessError) as caught:
                subprocess.check_output([sys.executable, HERE / "archive.py", lab.path,
                                         "--restore", key, "--output", bad],
                                        stderr=subprocess.STDOUT, timeout=60)
            self.assertIn(b"checksum mismatch", caught.exception.output)
            self.assertFalse(bad.exists())

    def test_nightly(self):
        lab = self.lab
        cmd = [sys.executable, HERE / "archive.py", lab.path]

        def run(*args, ok=True):
            result = subprocess.run([*cmd, *args], capture_output=True, timeout=60)
            self.assertEqual(result.returncode == 0, ok, result.stderr)
            return result.stdout.decode().strip()

        daily = lab.root / "nightly"
        daily.mkdir()
        state = lab.root / "archive-state"
        state.mkdir()
        lab.cfg.update(archive_state=str(state), nightly=dict(archive_dir=str(daily)))
        lab.path.write_text(json.dumps(lab.cfg))
        with contextlib.closing(lab.connect()) as c:
            c.call(b"SET", b"date", b"yesterday")
            normal = run()
            first = run("--nightly")
            c.call(b"SET", b"date", b"today")
            second = run("--nightly")
        self.assertNotEqual(first, second)
        self.assertEqual((state / "last-archive.json").read_bytes(),
                         (lab.root / "archives" / (normal + ".json")).read_bytes())
        marker = (state / "last-nightly.json").read_bytes()
        self.assertEqual(marker, (daily / (second + ".json")).read_bytes())
        self.assertEqual(json.loads(marker)["schedule"], "nightly")
        out = lab.root / "dump.rdb"
        run("--nightly", "--restore", first, "--output", out)
        sock = str(lab.root / "night.sock")
        proc = subprocess.Popen(
            ["redis-server", "--port", "0", "--unixsocket", sock, "--dir", lab.root,
             "--appendonly", "no", "--save", ""], stdout=subprocess.DEVNULL)
        try:
            eventually(lambda: os.path.exists(sock))
            self.assertEqual(subprocess.check_output(
                ["redis-cli", "--raw", "-s", sock, "GET", "date"]), b"yesterday\n")
        finally:
            proc.terminate()
            proc.wait(timeout=5)
        run("--nightly", "--restore", second, "--output", out, ok=False)
        with (daily / (first + ".gpg")).open("ab") as f:
            f.write(b"bad")
        run("--nightly", "--restore", first, "--output", lab.root / "bad.rdb", ok=False)
        self.assertFalse((lab.root / "bad.rdb").exists())
        lab.cfg["nightly"] = {"archive_dir": lab.cfg["archive_dir"]}
        lab.path.write_text(json.dumps(lab.cfg))
        run("--nightly", ok=False)
        self.assertEqual(marker, (state / "last-nightly.json").read_bytes())

    def test_reject_unverified_routes(self):
        from gateway import Gate
        lab = self.lab
        lab.stop("gateway")
        gate = Gate(lab.cfg, lab.root / "witness.json")
        self.addCleanup(gate.reset)
        gate.establish()
        addr = election(lab.cfg)[1]
        with contextlib.closing(lab.connect(addr)) as raw:
            raw.call(b"CONFIG", b"SET", b"appendfsync", b"everysec")
            with self.assertRaises(Unavailable):
                gate.establish()
            raw.call(b"CONFIG", b"SET", b"appendfsync", b"always")
            original = raw.call(b"GET", COMMIT)
            raw.call(b"SET", COMMIT, b"stale")
            with self.assertRaises(Unavailable):
                gate.establish()
            self.assertEqual(raw.call(b"GET", COMMIT), b"stale")
            raw.call(b"SET", COMMIT, original)
        gate.establish()
        for s in lab.cfg["sentinels"][:2]:
            lab.stop(s, abrupt=True)
        with self.assertRaises(Unavailable):
            gate.establish()

    def test_interrupted_confirmation(self):
        from gateway import Gate
        from unittest.mock import patch
        lab = self.lab
        lab.stop("gateway")
        gate = Gate(lab.cfg, lab.root / "witness.json")
        self.addCleanup(gate.reset)
        gate.establish()
        barrier = gate.barrier
        attempts = []

        def interrupt(conn):
            attempts.append(True)
            if len(attempts) == 1:
                raise EOFError
            barrier(conn)

        with patch.object(gate, "barrier", interrupt):
            self.assertEqual(gate.apply([[b"INCR", b"counter"]], False), 1)
        self.assertEqual(len(attempts), 2)
        self.assertEqual(gate.apply([[b"GET", b"counter"]], False), b"1")
        self.assertIsNone(gate.state["pending"])

    def test_select_and_adoption(self):
        from gateway import Gate
        lab = self.lab
        lab.stop("gateway")
        lab.cfg["database"] = 11
        lab.path.write_text(json.dumps(lab.cfg))
        with self.assertRaises(ValueError):
            Gate(lab.cfg, lab.root / "witness.json")
        with contextlib.closing(lab.connect(election(lab.cfg)[1])) as raw:
            raw.call(b"SELECT", b"11")
            raw.call(b"SET", b"i1", b"root")
            run_id = raw.info(b"server")[b"run_id"].decode()
        state = lab.root / "separate"
        state.mkdir()
        lab.cfg["state"] = str(state)
        lab.path.write_text(json.dumps(lab.cfg))
        subprocess.run([sys.executable, HERE / "gateway.py", lab.path, "--adopt", run_id],
                       timeout=40, check=True)
        lab.start("gateway", HERE / "gateway.py", lab.path)
        with contextlib.closing(eventually(lab.connect)) as client:
            self.assertIsInstance(client.pipeline([(b"GET", b"i1")])[0], Error)
            self.assertEqual(client.call(b"SELECT", b"11"), b"OK")
            self.assertEqual(client.call(b"GET", b"i1"), b"root")
            self.assertEqual(client.call(b"EVAL", b"return redis.call('EXISTS', KEYS[1])",
                                         b"1", COMMIT), 1)
            self.assertIsInstance(client.pipeline([(b"SELECT", b"0")])[0], Error)

    def test_full_restart(self):
        lab = self.lab
        with contextlib.closing(lab.connect()) as c:
            c.call(b"SET", b"file", b"committed")
            c.call(b"HSET", b"flock:9", b"existing", b"W")
        for name in reversed(list(lab.processes)):
            lab.stop(name, abrupt=True)
        for kind in ["nodes", "sentinels"]:
            for i in range(3):
                lab.node(kind, i, new=False)
        eventually(lambda: election(lab.cfg))
        lab.gateway()
        with contextlib.closing(lab.connect()) as c:
            self.assertEqual(c.call(b"GET", b"file"), b"committed")
            self.assertEqual(c.call(b"HGET", b"flock:9", b"existing"), b"W")

    def test_promotion(self):
        lab = self.lab
        with contextlib.closing(lab.connect()) as a, contextlib.closing(lab.connect()) as b:
            self.assertEqual(a.call(b"SET", b"binary", b"\0\r\n\xff"), b"OK")
            result = a.pipeline([(b"MULTI",), (b"HSET", b"flock:17", b"owner", b"W"),
                                 (b"INCR", b"nextchunk"), (b"EXEC",)])
            self.assertEqual(result, [b"OK", b"QUEUED", b"QUEUED", [1, 1]])
            self.assertEqual(b.call(b"HKEYS", b"flock:17"), [b"owner"])
            old = election(lab.cfg)[1]
            lab.stop(old, abrupt=True)
            # Both existing downstream connections must survive promotion.
            self.assertEqual(a.call(b"GET", b"binary"), b"\0\r\n\xff")
            new = election(lab.cfg)[1]
            self.assertNotEqual(old, new)
            self.assertEqual(b.call(b"HGET", b"flock:17", b"owner"), b"W")
            self.assertEqual(a.call(b"INCR", b"nextchunk"), 2)
            self.assertIsInstance(a.pipeline([(b"SET", COMMIT, b"wrong")])[0], Error)
            lab.node("nodes", lab.cfg["nodes"].index(old), new=False)
            def caught_up():
                with contextlib.closing(lab.connect(old)) as c:
                    return c.call(b"ROLE")[0] == b"slave" and c.call(b"GET", b"nextchunk") == b"2"
            eventually(caught_up, 75)
        lab.stop("gateway", abrupt=True)
        lab.gateway()
        with contextlib.closing(lab.connect()) as c:
            self.assertEqual(c.call(b"GET", b"nextchunk"), b"2")
            self.assertEqual(c.call(b"HKEYS", b"flock:17"), [b"owner"])


if __name__ == "__main__":
    unittest.main()
