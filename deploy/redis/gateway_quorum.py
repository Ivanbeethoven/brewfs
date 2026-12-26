"""Quorum ownership and durable commit history for a BrewFS gateway pair."""
import base64
import http.client
import json
import logging
import secrets
import ssl
import threading
import time
from urllib.parse import urlsplit


class LostLeadership(Exception):
    """Never retry a client mutation or fall back to the local witness."""


def b64(value):
    return base64.b64encode(value).decode("ascii")


def put(key, value, lease=None):
    body = {"key": key, "value": b64(value)}
    if lease is not None:
        body["lease"] = str(lease)
    return {"request_put": body}


class Quorum:
    """One process term. The owner expires, the witness never does.

    Each durable write tests both the owner and the revision we actually read.
    No lease deadline on a gateway's own clock can authorize a write.
    """

    def __init__(self, cfg):
        options = cfg["gateway_ha"]
        urls = options["endpoints"]
        self.ttl = options.get("lease_seconds", 12)
        if type(self.ttl) is not int or not 5 <= self.ttl <= 60:
            raise ValueError("lease_seconds must be between 5 and 60")
        if not isinstance(urls, list) or len(urls) != 3 or len(set(urls)) != 3:
            raise ValueError("configure three distinct etcd client endpoints")
        self.peers = []
        tls = None
        for url in urls:
            peer = urlsplit(url)
            if (peer.username or peer.password or peer.query or peer.fragment
                    or peer.path not in ("", "/") or not peer.hostname or not peer.port):
                raise ValueError("expected an etcd origin with an explicit port")
            if peer.scheme == "https":
                if tls is None:
                    tls = ssl.create_default_context(cafile=options["ca_file"])
                    tls.load_cert_chain(options["cert_file"], options["key_file"])
                client = http.client.HTTPSConnection(peer.hostname, peer.port, timeout=1.25,
                                                      context=tls)
            elif peer.scheme == "http" and peer.hostname == "127.0.0.1":
                client = http.client.HTTPConnection(peer.hostname, peer.port, timeout=1.25)
            else:
                raise ValueError("etcd requires mutual TLS outside loopback")
            self.peers.append(client)
        self.term = secrets.token_hex(24).encode()
        prefix = b"/brewfs/gateway/" + cfg["volume"].encode()
        self.owner = b64(prefix + b"/owner")
        self.key = b64(prefix + b"/witness")
        self.current = None
        self.revision = 0
        self.stopped = threading.Event()
        self.lock = threading.Lock()
        self.cluster = None
        self.deadline = 0

    @property
    def prefix(self):
        return str(self.cluster).encode() + b"/"

    @property
    def fence(self):
        return self.prefix + self.term

    def _post(self, method, body):
        # A failed write response is ambiguous. Only the next owner may
        # reconcile it. Rotate endpoints on the next campaign, not mid-CAS.
        conn = self.peers[0]
        try:
            conn.request("POST", "/v3/" + method, json.dumps(body),
                         {"Content-Type": "application/json"})
            resp = conn.getresponse()
            data = json.loads(resp.read(131073))
            cluster = data["header"]["cluster_id"]
            if resp.status != 200 or (self.cluster and self.cluster != cluster):
                raise ValueError("etcd response or cluster mismatch")
            self.cluster = cluster
            return data
        except (OSError, http.client.HTTPException, ValueError, KeyError, TypeError) as err:
            conn.close()
            self.peers.append(self.peers.pop(0))
            raise LostLeadership("etcd unavailable or outcome unknown") from err

    def _txn(self, tests, actions):
        return self._post("kv/txn", {"compare": tests, "success": actions})

    def _owned(self):
        return {"key": self.owner, "target": "VALUE", "value": b64(self.term)}

    def _acquire(self, renew):
        if not renew and self._post("kv/range", {"key": self.owner}).get("kvs"):
            return False
        started = time.monotonic()
        grant = self._post("lease/grant", {"TTL": str(self.ttl)})
        lease = grant.get("ID")
        if not lease or not int(lease) or int(grant.get("TTL", 0)) < self.ttl:
            raise LostLeadership("lease unavailable")
        test = self._owned() if renew else {"key": self.owner, "target": "VERSION", "version": "0"}
        actions = [put(self.owner, self.term, lease)]
        if not renew:
            actions.append({"request_range": {"key": self.key}})
        data = self._txn([test], actions)
        if not data.get("succeeded"):
            return False
        self.deadline = started + self.ttl
        if not renew:
            records = data["responses"][1]["response_range"].get("kvs", [])
            if records:
                self.revision = int(records[0]["mod_revision"])
                self.current = base64.b64decode(records[0]["value"], validate=True)
        return True

    def campaign(self, once=False):
        while True:
            try:
                with self.lock:
                    if self._acquire(False):
                        return
            except LostLeadership:
                if once:
                    raise
            if once:
                raise LostLeadership("another gateway owns the volume")
            time.sleep(1 + secrets.randbelow(300) / 1000)

    def maintain(self):
        # Renew by attaching a fresh lease under the same ownership check.
        # Detached leases expire on their own. Never recreate a lost owner.
        try:
            while not self.stopped.wait(self.ttl / 3):
                with self.lock:
                    if not self._acquire(True):
                        break
        except LostLeadership:
            logging.warning("lost etcd renewal, withdrawing listener")
        finally:
            self.stopped.set()

    def check(self, value=None):
        with self.lock:
            try:
                if self.stopped.is_set() or time.monotonic() >= self.deadline:
                    raise LostLeadership("lease no longer current")
                tests = [self._owned(), {"key": self.key, "target": "MOD",
                                         "mod_revision": str(self.revision)}]
                reply = self._txn(tests, [] if value is None else [put(self.key, value)])
                if not reply.get("succeeded"):
                    raise LostLeadership("ownership or witness changed")
                if value is not None:
                    self.revision = int(reply["header"]["revision"])
                    self.current = value
            except Exception:
                self.stopped.set()
                raise

    def release(self):
        # Only for successful offline initialization, before opening a listener.
        with self.lock:
            self.stopped.set()
            self._txn([self._owned()], [{"request_delete_range": {"key": self.owner}}])

    def close(self):
        self.stopped.set()
        for conn in self.peers:
            conn.close()
