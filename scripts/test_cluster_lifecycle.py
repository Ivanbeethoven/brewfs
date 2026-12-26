#!/usr/bin/env python3
"""BrewFS cluster lifecycle. Requires the workspace build, Redis and /dev/fuse.
All processes, files, credentials, and loopback listeners are private to this test.
"""
import contextlib
import json
import os
from pathlib import Path
import secrets
import shutil
import signal
import socket
import subprocess as sp
import sys
import tempfile
import time
import urllib.error
import urllib.request


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def until(action, process=None, seconds=25):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if process is not None and process.poll() is not None:
            raise RuntimeError(f"subprocess exited: {process.returncode}")
        try:
            result = action()
            if result:
                return result
        except (ConnectionError, urllib.error.URLError):
            pass
        time.sleep(0.1)
    raise TimeoutError("condition was not reached")


@contextlib.contextmanager
def running(directory, argv, env, label):
    log = directory / f"{label}.log"
    with log.open("wb") as output:
        process = sp.Popen(argv, cwd=directory, env=env, stdout=output, stderr=output)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(10)
                except sp.TimeoutExpired:
                    process.kill()
                    process.wait()


def test(exe, root):
    env = {key: value for key, value in os.environ.items() if not key.startswith("BREWFS_")}
    env.update(HOME=str(root), RUST_LOG="warn", BREWFS_LEASE_TTL_MS="5000",
               BREWFS_METADATA_SYNC="remote", BREWFS_CONSOLE_TOKEN=secrets.token_hex(24))
    env["BREWFS_REGISTRY_DIR"] = str(root / "runtime")
    address = f"127.0.0.1:{port()}"
    rc = port()
    while address.endswith(f":{rc}"):
        rc = port()
    password = secrets.token_hex(24)
    env["TEST_REDIS_URL"] = f"redis://:{password}@127.0.0.1:{rc}/0"
    catalog = {"backend": "redis", "namespace": "test-overlay", "url_env": "TEST_REDIS_URL",
               "stable_cluster_id": "isolated-test"}
    (root / "manager-catalogs.json").write_text(json.dumps({"catalogs": {"test": catalog}}))
    (root / "static").mkdir()
    (root / "static" / "index.html").write_text("<html></html>")
    (root / "objects").mkdir()
    (root / "runtime").mkdir()
    redis_config = root / "redis.conf"
    redis_config.write_text(f"bind 127.0.0.1\nport {rc}\nrequirepass {password}\nappendonly yes\nappendfsync always\nsave \"\"\n")
    redis = [os.getenv("BREWFS_TEST_REDIS_BIN") or "redis-server", str(redis_config)]
    console = [exe, "console", "--listen", address, "--state-dir", str(root),
               "--runtime-dir", str(root / "runtime"), "--static-dir", str(root / "static")]
    http = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def api(path, body=None, key=None, expected=200, method=None):
        headers = {"Authorization": "Bearer " + env["BREWFS_CONSOLE_TOKEN"]}
        data = None
        if key:
            headers["Idempotency-Key"] = key
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(f"http://{address}/api/v1{path}", data, headers, method=method)
        try:
            response = http.open(req, timeout=20)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            raw = response.read()
            assert response.status == expected, (path, response.status, raw[:500])
            return json.loads(raw)

    def operation(path, body, key, method=None):
        op = api(path, body, key, 202, method)
        def result():
            current = api("/operations/" + op["id"])
            if current["state"] in ("accepted", "running"):
                return None
            assert current["state"] == "succeeded", current
            return current
        return until(result)

    @contextlib.contextmanager
    def mount(workspace, label, ticket, fail=False, crash=False):
        point = root / label
        point.mkdir()
        cfg = root / (label + ".yaml")
        cfg.write_text(json.dumps({"meta": {"backend": "redis", "redis": {"url": env["TEST_REDIS_URL"]}},
                                   "workspace_namespace": catalog["namespace"],
                                   "data": {"backend": "local-fs", "localfs": {"data_dir": str(root / "objects")}},
                                   "cache": {"root": str(root / ("cache-" + label))}}))
        cmd = [exe, "mount", "--volume-format", "workspace", "--workspace", workspace,
               "--config", str(cfg), "--fuse-workers", "2", str(point)]
        if ticket is None:
            cmd[-1:-1] = ["--mount-mode", "shared"]
            local = env
        else:
            local = dict(env, BREWFS_WORKSPACE_CLIENT=ticket["client"],
                         BREWFS_RESUME_ID=ticket["request_id"])
        with running(root, cmd, local, label) as proc:
            try:
                if fail:
                    assert proc.wait(20) != 0 and not point.is_mount(), "old ticket accepted"
                else:
                    until(point.is_mount, proc)
                yield point
                if crash:
                    proc.kill()
                    proc.wait(10)
                    sp.run(["fusermount3", "-u", str(point)], check=False, timeout=10)
                elif not fail:
                    proc.send_signal(signal.SIGINT)
                    assert proc.wait(25) == 0
            finally:
                if point.is_mount():
                    sp.run(["fusermount3", "-u", str(point)], check=True, timeout=10)

    with running(root, redis, env, "redis") as db, running(root, console, env, "console") as manager:
        until(lambda: api("/capabilities")["checkpoint"], manager)
        assert db.poll() is None
        op = operation("/volumes", {"mode": "initialize", "catalog_ref": "test",
                                   "confirm_empty": True}, "init")
        vol = "/volumes/" + op["volume_id"]
        source = api(vol)["root_workspace_id"]
        def ws(w):
            return vol + "/workspaces/" + w
        def resume(w, who):
            return api(ws(w) + "/resume", {"client": who}, who)
        def snapshot(w, name):
            return api(ws(w) + "/snapshots", {"name": name}, name)
        def branch(revision, key, count=1):
            op = operation(vol + "/forks", {"revision": revision, "count": count}, key)
            return [item["workspace_id"] for item in op["items"]]
        def discard(w):
            op = operation(ws(w) + "/discard", None, "discard-" + w, "POST")
            assert op["items"][0]["deletion_marked"]
        def clients():
            return api(vol + "/clients")["clients"]
        assert clients() == []
        first = resume(source, "client1")
        assert first == resume(source, "client1")
        print("PASS manager registration and idempotent resume", flush=True)
        api(ws(source) + "/resume", {"client": "wrong"}, "client1", 409)
        stale = resume(source, "racing")
        with mount(source, "first", first) as point:
            registrations = clients()
            assert len(registrations) == 1 and registrations[0]["client"] == "client1"
            assert registrations[0]["lease_id"] == resume(source, "client1")["consumed_by"]
            api(ws(source) + "/resume", {"client": "busy"}, "busy", 409)
            api(ws(source) + "/snapshots", {}, "busy-checkpoint", 409)
            with (point / "main").open("wb") as handle:
                handle.write(b"abcdef")
                handle.flush()
                os.fsync(handle.fileno())
            (point / "marker").write_bytes(b"original")
        assert clients() == []
        for index, invalid in enumerate((first, stale)):
            with mount(source, f"replay-{index}", invalid, fail=True):
                assert clients() == []
        with mount(source, "second", resume(source, "client2")) as point:
            assert (point / "main").read_bytes() == b"abcdef"
            assert clients()[0]["client"] == "client2"
        print("PASS cross-client resume, concurrent exclusion and stale request rejection", flush=True)

        snap = snapshot(source, "v1")
        assert snap == snapshot(source, "v1")
        api(ws(source) + "/snapshots", {"name": "v1"}, "another-key", 409)
        assert snap in api(vol + "/snapshots")["snapshots"]
        left, right = branch(snap["revision"], "fork-two", 2)
        assert left != right
        with (mount(left, "left", resume(left, "left-pod")) as point,
              mount(right, "parallel", resume(right, "second-pod")) as peer):
            assert {item["client"] for item in clients()} == {"left-pod", "second-pod"}
            assert (point / "main").read_bytes() == b"abcdef"
            (point / "marker").unlink()
            with (point / "main").open("r+b") as handle:
                handle.seek(1)
                handle.write(b"XY")
                handle.flush()
                handle.truncate(4)
                handle.truncate(6)
                os.fsync(handle.fileno())
            assert (point / "main").read_bytes() == b"aXYd\0\0"
            assert (peer / "main").read_bytes() == b"abcdef"
            assert (peer / "marker").read_bytes() == b"original"
        for label, workspace in [("parent", source), ("sibling", right)]:
            with mount(workspace, label, resume(workspace, label)) as point:
                assert (point / "main").read_bytes() == b"abcdef"
                assert (point / "marker").read_bytes() == b"original"
        print("PASS immutable snapshot, fork and parent/sibling isolation", flush=True)

        second = snapshot(left, "v2")
        discard(left)
        child, = branch(second["revision"], "fork-after-discard")
        with mount(child, "child", resume(child, "child-pod")) as point:
            assert (point / "main").read_bytes() == b"aXYd\0\0"
            assert not (point / "marker").exists()
            assert api(ws(child))["layer_depth"] == 2
        assert clients() == []
        print("PASS snapshot after overwrite/truncate/unlink and fork after discard", flush=True)

        with mount(right, "before-crash", resume(right, "crashing-pod"), crash=True) as point:
            with (point / "durable").open("wb") as handle:
                handle.write(b"before-crash")
                handle.flush()
                os.fsync(handle.fileno())
        api(ws(right) + "/resume", {"client": "early"}, "early", 409)
        until(lambda: not clients())
        with mount(right, "replacement", resume(right, "replacement-pod")) as point:
            assert (point / "durable").read_bytes() == b"before-crash"
            assert (point / "main").read_bytes() == b"abcdef"
        print("PASS replacement after writer crash and lease expiry", flush=True)

        with mount(right, "shared", None) as point:
            assert (point / "main").read_bytes() == b"abcdef"
            assert clients() == []
            api(ws(right) + "/resume", {"client": "exclusive"}, "vs-shared", 409)
            api(ws(right) + "/snapshots", {}, "while-shared", 409)
        snapshot(right, "after-shared")
        print("PASS shared session fences snapshot and exclusive resume", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Assertions must be enabled")
    root = Path(tempfile.mkdtemp(prefix="brewfs-cluster-"))
    try:
        test(str(Path(sys.argv[1]).resolve(strict=True)), root)
    except BaseException:
        print(f"Private test files retained at {root}", file=sys.stderr)
        raise
    if any(path.is_mount() for path in root.iterdir() if path.is_dir()):
        raise RuntimeError("refusing to remove a live mount")
    shutil.rmtree(root)
