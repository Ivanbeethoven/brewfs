"""Standalone acceptance with a real Redis, no Sentinel or etcd processes."""
import contextlib
import json
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from gateway import ATTR_LOOKUP, Gate, OFFLINE, OK
from ha_common import COMMIT, Connection, Unavailable, config, publish
from test_ha import HERE, Lab, eventually


class StandaloneLab(Lab):
    def __init__(self, root):
        super().__init__(root)
        self.address = self.cfg["nodes"][0]
        self.cfg.update(mode="standalone", nodes=[self.address])
        for key in ("sentinels", "sentinel_file", "down_ms"):
            del self.cfg[key]
        for name in ("daily", "backups"):
            (root / name).mkdir()
        self.cfg.update(nightly=dict(archive_dir=str(root / "daily")),
                        archive_state=str(root / "backups"))
        self.path.write_text(json.dumps(self.cfg))

    def launch_nodes(self):
        self.node("nodes", 0)
        self.wait_node()

    def wait_node(self):
        def ready():
            if self.processes[self.address].poll() is not None:
                raise AssertionError("standalone node exited")
            with contextlib.closing(self.connect(self.address)) as c:
                return c.call(b"PING") == b"PONG"
        eventually(ready, 10)


class StandaloneTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.lab = StandaloneLab(Path(directory.name))
        self.addCleanup(self.lab.close)

    def test_explicit_configuration(self):
        lab = self.lab
        self.assertEqual(config(lab.path), lab.cfg)
        example = config(HERE / "standalone.example.json")
        self.assertEqual(example["mode"], "standalone")
        relay = config(HERE / "standalone-relay.example.json")
        self.assertEqual(relay["gateway_relay"], [example["listen"]])
        for fields in (dict(mode="automatic"), dict(sentinels=[]), dict(gateway_ha={}),
                       dict(gateway_relay=[]), dict(nodes=[]), dict(nodes=["192.0.2.1:6379"]),
                       dict(nodes=[lab.address, lab.address]), dict(listen=lab.address)):
            with self.subTest(fields=fields), self.assertRaises(ValueError):
                lab.path.write_text(json.dumps({**lab.cfg, **fields}))
                config(lab.path)

    def test_process_crashes_and_stale_data(self):
        lab = self.lab
        lab.launch()
        with contextlib.closing(lab.connect()) as c:
            self.assertEqual(c.call(b"SET", b"writer", b"A", b"NX"), OK)
            with contextlib.closing(lab.connect(lab.address)) as raw:
                previous = raw.call(b"GET", COMMIT)
            self.assertEqual(c.call(b"INCR", b"version"), 1)
            lab.stop(lab.address, abrupt=True)
            lab.node("nodes", 0, new=False)
            self.assertIsNone(c.call(b"SET", b"writer", b"B", b"NX"))
            self.assertEqual(c.call(b"GET", b"version"), b"1")
        lab.stop("gateway", abrupt=True)
        lab.stop(lab.address, abrupt=True)
        lab.node("nodes", 0, new=False)
        lab.wait_node()
        lab.gateway()
        with contextlib.closing(lab.connect()) as c:
            self.assertEqual(c.call(b"GET", b"writer"), b"A")
            self.assertEqual(c.call(b"INCR", b"version"), 2)
        lab.stop("gateway")
        gate = Gate(lab.cfg, lab.root / "witness.json")
        self.addCleanup(gate.reset)
        with contextlib.closing(lab.connect(lab.address)) as raw:
            raw.call(b"SET", COMMIT, previous)
            with self.assertRaisesRegex(Unavailable, "divergent"):
                gate.establish()

    def test_exit_after_exec_before_witness_sync(self):
        lab = self.lab
        lab.launch()
        lab.stop("gateway")
        state = lab.root / "witness.json"
        gate = Gate(lab.cfg, state)
        self.addCleanup(gate.reset)
        gate.ready()
        with patch.object(gate, "barrier", side_effect=SystemExit), self.assertRaises(SystemExit):
            gate.apply([[b"INCR", b"once"]], False)
        gate.reset()
        lab.gateway()
        with contextlib.closing(lab.connect()) as c:
            self.assertEqual(c.call(b"GET", b"once"), b"1")
            self.assertEqual(c.call(b"INCR", b"once"), 2)

    def test_attribute_lookup_is_read_only_and_other_scripts_stay_durable(self):
        lab = self.lab
        lab.launch()
        state = lab.root / "witness.json"
        source = (HERE.parent.parent / "src/meta/stores/redis/mod.rs").read_text()
        lookup = source.split('const LOOKUP_WITH_ATTR_LUA: &str = r#"', 1)[1].split('"#;', 1)[0]
        with contextlib.closing(lab.connect()) as c:
            script = c.call(b"SCRIPT", b"LOAD", lookup.encode())
            self.assertEqual(script, ATTR_LOOKUP)
            c.call(b"HSET", b"d1", b"child", b"2")
            c.call(b"SET", b"i2", b"{}")
            before = state.read_bytes()
            for name in (b"child", b"missing"):
                reply = c.call(b"EVALSHA", script, b"1", b"d1", name, b"i")
                self.assertEqual(json.loads(reply)["ok"], name == b"child")
            self.assertEqual(state.read_bytes(), before)
            other = c.call(b"SCRIPT", b"LOAD", b"return redis.call('INCR',KEYS[1])")
            self.assertEqual(c.call(b"EVALSHA", other, b"1", b"revision"), 1)
            self.assertNotEqual(state.read_bytes(), before)
        lab.stop("gateway")
        gate = Gate(lab.cfg, state)
        self.addCleanup(gate.reset)
        with patch("gateway.ATTR_LOOKUP", other):
            reply = gate.apply([[b"EVALSHA", other, b"1", b"revision"]], False)
            self.assertIn(b"Write commands are not allowed", reply)
        self.assertEqual(gate.apply([[b"GET", b"revision"]], False), b"1")

    def test_disconnect_before_dispatch_releases_watch_and_drops_write(self):
        lab = self.lab
        lab.launch()
        lab.stop("gateway")
        gate = Gate(lab.cfg, lab.root / "witness.json")
        self.addCleanup(gate.reset)
        for atomic in (False, True):
            result = gate.apply([[b"INCR", b"discarded"]], atomic, lambda: True)
            self.assertEqual(result, OFFLINE)
            self.assertIsNone(gate.apply([[b"GET", b"discarded"]], False))
        self.assertEqual(gate.apply([[b"INCR", b"discarded"]], False), 1)

    def test_reservation_and_publication_failure(self):
        lab = self.lab
        lab.launch()
        lab.stop("gateway")
        state = lab.root / "witness.json"
        gate = Gate(lab.cfg, state)
        self.addCleanup(gate.reset)
        gate.ready()
        reserved = json.loads(state.read_bytes())["reserved"]
        with patch("gateway.publish", wraps=publish) as sync:
            self.assertIsNone(gate.apply([[b"GET", b"counter"]], False))
            sync.assert_not_called()
            self.assertEqual(gate.apply([[b"INCR", b"counter"]], False), 1)
            sync.assert_called_once()
        self.assertEqual(json.loads(state.read_bytes())["stable"], reserved)
        with patch("gateway.publish", side_effect=OSError("test sync failure")):
            self.assertEqual(gate.apply([[b"INCR", b"counter"]], False), OFFLINE)
        self.assertTrue(gate.failed)
        self.assertEqual(gate.apply([[b"INCR", b"counter"]], False), OFFLINE)
        gate.reset()
        lab.gateway()
        with contextlib.closing(lab.connect()) as c:
            self.assertEqual(c.call(b"GET", b"counter"), b"2")

    def test_relay_keeps_client_session_across_process_restart(self):
        lab = self.lab
        lab.cfg["database"] = 11
        lab.path.write_text(json.dumps(lab.cfg))
        lab.launch_nodes()
        subprocess.run([sys.executable, HERE / "gateway.py", lab.path, "--init"],
                       timeout=35, check=True)
        def start_gateway():
            lab.start("gateway", HERE / "gateway.py", lab.path)
            def ready():
                with contextlib.closing(lab.connect()) as c:
                    c.call(b"SELECT", b"11")
                    return c.call(b"BREWFS.STANDALONE", b"brewfs-test") == b"PONG"
            eventually(ready, 10)
        start_gateway()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            address = "127.0.0.1:%d" % sock.getsockname()[1]
        relay = lab.root / "relay.json"
        relay.write_text(json.dumps(dict(mode="standalone-relay", listen=address,
                                         volume=lab.cfg["volume"], database=11,
                                         gateway_relay=[lab.cfg["listen"]])))
        lab.start("relay", HERE / "gateway.py", relay, "--relay")
        with contextlib.closing(eventually(lambda: Connection(address), 10)) as c:
            c.call(b"SELECT", b"11")
            self.assertEqual(c.call(b"SET", b"lock", b"alice", b"NX"), OK)
            lab.stop("gateway", abrupt=True)
            lab.stop(lab.address, abrupt=True)
            lab.node("nodes", 0, new=False)
            lab.wait_node()
            start_gateway()
            self.assertIsNone(c.call(b"SET", b"lock", b"bob", b"NX"))
            self.assertEqual(c.call(b"GET", b"lock"), b"alice")
            self.assertEqual(c.call(b"INCR", b"version"), 1)

    def test_no_durability_downgrade_or_empty_restart(self):
        lab = self.lab
        lab.launch()
        lab.stop("gateway")
        with contextlib.closing(lab.connect(lab.address)) as c:
            c.call(b"CONFIG", b"SET", b"appendfsync", b"everysec")
            with self.assertRaises(Unavailable):
                c.check(b"master", standalone=True)
        lab.stop(lab.address)
        folder = lab.root / lab.address
        (folder / "appendonlydir").rename(folder / "saved")
        proc = subprocess.run([sys.executable, HERE / "node.py", lab.path, "nodes", "0", folder],
                              timeout=5, capture_output=True)
        self.assertNotEqual(proc.returncode, 0)
        self.assertFalse((folder / "appendonlydir").exists())

    def test_backups_and_offline_restore(self):
        lab = self.lab
        lab.launch()
        def archive(*args):
            return subprocess.check_output([sys.executable, HERE / "archive.py", lab.path,
                                            *args], timeout=45).decode().strip()

        with contextlib.closing(lab.connect()) as c:
            c.call(b"SET", b"revision", b"first")
            first = archive()
            c.call(b"SET", b"revision", b"second")
            second = archive("--nightly")
        lab.stop("gateway")
        lab.stop(lab.address)
        for key, kind, value, args in ((first, "archive", b"first", []),
                                       (second, "nightly", b"second", ["--nightly"])):
            marker = lab.root / "backups" / ("last-" + kind + ".json")
            record = json.loads(marker.read_bytes())
            self.assertEqual((record["id"], record["source"]), (key, "standalone"))
            target = lab.root / (key + ".rdb")
            archive(*args, "--restore", key, "--output", str(target))
            sock = lab.root / "restore.sock"
            lab.processes["restore"] = subprocess.Popen([
                "redis-server", "--port", "0", "--unixsocket", sock, "--dir", lab.root,
                "--dbfilename", target.name, "--save", ""], stdout=subprocess.DEVNULL)
            def recovered():
                return subprocess.run(["redis-cli", "-s", sock, "GET", "revision"],
                                      timeout=3, capture_output=True).stdout.strip()
            self.assertEqual(eventually(recovered, 10), value)
            lab.stop("restore")


if __name__ == "__main__":
    unittest.main()
