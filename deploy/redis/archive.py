"""Scheduled encrypted metadata backup and restore to a new offline RDB."""
import argparse
import contextlib
import datetime as dt
import hashlib
import hmac
import json
import os
import re
import secrets
import shutil
import subprocess
import tempfile
from pathlib import Path
from urllib.parse import urlsplit

from ha_common import (
    COMMIT, Connection, Unavailable, config, election, endpoint, exclusive, publish, secret,
)


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def run(*args, **kwargs):
    subprocess.run(args, check=True, stdout=subprocess.DEVNULL, timeout=1800, **kwargs)


def transfer(cfg, name, path, upload):
    """Publish immutable unique objects. Credentials are not command arguments."""
    if "s3" not in cfg:
        remote = Path(cfg["archive_dir"]) / name
        source, target = (path, remote) if upload else (remote, path)
        with source.open("rb") as src, target.open("xb") as dest:
            shutil.copyfileobj(src, dest)
            dest.flush()
            os.fsync(dest.fileno())
        fd = os.open(target.parent, os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
        return

    opts = cfg["s3"]
    url = opts["url"].rstrip("/") + "/" + name
    parts = urlsplit(url)
    if not (parts.scheme == "https" or
            (parts.scheme == "http" and parts.hostname == "127.0.0.1")):
        raise ValueError("use HTTPS for remote storage")
    credentials = secret(opts, "credentials")
    if not re.fullmatch(rb"[a-zA-Z0-9._-]+:[a-zA-Z0-9_./+=-]+", credentials):
        raise ValueError("expected access-key:secret-key in credentials_file")
    args = ["curl", "-q", "--fail", "--silent", "--show-error", "--config", "-",
            "--aws-sigv4", "aws:amz:" + opts["region"] + ":s3", "--url", url]
    if upload:
        args.extend(["--header", "If-None-Match: *", "--upload-file", path,
                     "--header", "x-amz-content-sha256: " + sha(path)])
    else:
        args.extend(["--output", path])
    run(*args, input=b'user = "' + credentials + b'"\n')


def checked_upload(cfg, name, path):
    transfer(cfg, name, path, True)
    verify = path.with_suffix(".readback")
    transfer(cfg, name, verify, False)
    if sha(verify) != sha(path):
        raise ValueError("read-back mismatch")
    verify.unlink()


def standalone_snapshot(cfg, path):
    # A single process must serve both checks and the intervening full sync.
    # Use the same live connection before/after to catch a restart even on DB 0.
    address = cfg["nodes"][0]
    host, port = endpoint(address)
    password = secret(cfg, "redis")
    with contextlib.closing(Connection(address, password)) as master:
        master.call(b"SELECT", str(cfg.get("database", 0)).encode())
        prefix = cfg["volume"].encode() + b"/standalone/"

        def verify():
            master.check(b"master", standalone=True)
            marker = master.call(b"GET", COMMIT)
            if not marker or not marker.startswith(prefix):
                raise Unavailable("missing standalone volume marker")
            return master.info(b"server")[b"run_id"]

        run_id = verify()
        state = master.info(b"persistence")
        if (state[b"rdb_bgsave_in_progress"] != b"0"
                or state[b"aof_rewrite_in_progress"] != b"0"):
            raise Unavailable("snapshot or rewrite in progress; retry later")
        run("redis-cli", "-h", host, "-p", str(port), "--rdb", path,
            env={**os.environ, "REDISCLI_AUTH": password.decode()})
        if verify() != run_id:
            raise Unavailable("standalone process changed during snapshot")
        run("redis-check-rdb", path)
        return dict(source="standalone", run_id=run_id.decode())


def snapshot(cfg, path):
    if cfg.get("mode") == "standalone":
        return standalone_snapshot(cfg, path)
    epoch, primary = election(cfg)
    password = secret(cfg, "redis")
    with contextlib.closing(Connection(primary, password)) as master:
        master.check(b"master")
        start = master.info(b"replication")
        master.call(b"SELECT", str(cfg.get("database", 0)).encode())
        marker = master.call(b"GET", COMMIT)
        if not marker or not marker.startswith(cfg["volume"].encode() + b"/"):
            raise Unavailable("missing volume marker")
        for address in cfg["nodes"]:
            if address == primary:
                continue
            try:
                with contextlib.closing(Connection(address, password)) as peer:
                    peer.check(b"slave")
                    info = peer.info(b"replication")
                    if (info[b"master_link_status"] == b"up"
                            and info[b"master_sync_in_progress"] == b"0"
                            and info[b"master_replid"] == start[b"master_replid"]
                            and int(info[b"slave_repl_offset"]) >= int(start[b"master_repl_offset"])
                            and peer.info(b"persistence")[b"rdb_bgsave_in_progress"] == b"0"):
                        break
            except (OSError, EOFError, Unavailable):
                continue
        else:
            raise Unavailable("no caught-up replica")
        host, port = endpoint(address)
        # Use Redis's replication snapshot instead of copying a live AOF.
        run("redis-cli", "-h", host, "-p", str(port), "--rdb", path,
            env={**os.environ, "REDISCLI_AUTH": password.decode()})
        end = master.info(b"replication")
        with contextlib.closing(Connection(address, password)) as peer:
            peer.check(b"slave")
            after = peer.info(b"replication")
        if (election(cfg) != (epoch, primary) or after[b"master_link_status"] != b"up"
                or after[b"master_replid"] != start[b"master_replid"]
                or start[b"master_replid"] != end[b"master_replid"]):
            raise Unavailable("replication generation changed during snapshot")
        run("redis-check-rdb", path)
        return dict(epoch=epoch, replid=start[b"master_replid"].decode(),
                    offset_before=int(start[b"master_repl_offset"]),
                    offset_after=int(end[b"master_repl_offset"]))


def gpg(cfg, src, dest, decrypt=False):
    home = src.parent / "gpg"
    home.mkdir(mode=0o700)
    run("gpg", "--homedir", home, "--batch", "--no-symkey-cache", "--pinentry-mode", "loopback",
        "--passphrase-file", cfg["encryption_file"], "--output", dest,
        *(["--decrypt"] if decrypt else ["--cipher-algo", "AES256", "--symmetric"]), src)


def signature(cfg, record):
    key = secret(cfg, "signing")
    if len(key) < 32 or len(secret(cfg, "encryption")) < 32 or key == secret(cfg, "encryption"):
        raise ValueError("use independent encryption and signing keys of at least 32 bytes")
    return hmac.digest(key, json.dumps(record, sort_keys=True).encode(), "sha256").hex()


def backup(cfg, root, tmp, nightly=False):
    now = dt.datetime.now(dt.timezone.utc)
    name = cfg["volume"] + now.strftime("-%Y%m%dT%H%M%SZ-") + secrets.token_hex(12)
    plain, blob, index = tmp / "dump.rdb", tmp / "dump.gpg", tmp / "manifest.json"
    record = snapshot(cfg, plain)
    gpg(cfg, plain, blob)
    record.update(volume=cfg["volume"], database=cfg.get("database", 0),
                  id=name, scope="metadata-only", version=1,
                  started=now.isoformat(), rdb_sha256=sha(plain), ciphertext_sha256=sha(blob))
    if nightly:
        record["schedule"] = "nightly"
    record["hmac"] = signature(cfg, record)
    index.write_text(json.dumps(record, sort_keys=True))
    checked_upload(cfg, name + ".gpg", blob)
    checked_upload(cfg, name + ".json", index)
    marker = "last-nightly.json" if nightly else "last-archive.json"
    publish(root / marker, index.read_bytes())
    return name


def restore(cfg, tmp, name, output, nightly=False):
    if not re.fullmatch(r"[a-zA-Z0-9_-]{1,128}", name):
        raise ValueError("invalid backup ID")
    blob, index = tmp / "dump.gpg", tmp / "manifest.json"
    transfer(cfg, name + ".json", index, False)
    record = json.loads(index.read_bytes())
    tag = record.pop("hmac")
    if (not hmac.compare_digest(signature(cfg, record), tag)
            or record["volume"] != cfg["volume"] or record["id"] != name
            or record.get("schedule") != ("nightly" if nightly else None)
            or record["database"] != cfg.get("database", 0)):
        raise ValueError("manifest verification failed")
    transfer(cfg, name + ".gpg", blob, False)
    if sha(blob) != record["ciphertext_sha256"]:
        raise ValueError("encrypted object checksum mismatch")
    # Write privately, then publish with a no-replace hard link.
    with tempfile.TemporaryDirectory(dir=output.parent) as work:
        plain = Path(work) / "new.rdb"
        gpg(cfg, blob, plain, True)
        if sha(plain) != record["rdb_sha256"]:
            raise ValueError("RDB checksum mismatch")
        run("redis-check-rdb", plain)
        os.link(plain, output)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("config")
    parser.add_argument("--nightly", action="store_true",
                        help="use the dedicated nightly destination and success marker")
    parser.add_argument("--restore", metavar="ID")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if bool(args.restore) != bool(args.output):
        parser.error("--restore and --output go together")
    os.umask(0o077)
    cfg = config(args.config)
    root = Path(cfg.get("archive_state", cfg["state"]))
    if args.nightly:
        target = cfg.get("nightly")
        if not isinstance(target, dict) or set(target) not in ({"archive_dir"}, {"s3"}):
            parser.error("nightly requires exactly one archive_dir or s3 destination")
        if "archive_dir" in target:
            path = Path(target["archive_dir"])
            if not path.is_absolute() or ("archive_dir" in cfg and
                                          path.resolve() == Path(cfg["archive_dir"]).resolve()):
                parser.error("use a separate absolute nightly archive directory")
        elif target["s3"]["url"].rstrip("/") == cfg.get("s3", {}).get("url", "").rstrip("/"):
            parser.error("use a separate nightly bucket or prefix")
        cfg.pop("s3", None)
        cfg.pop("archive_dir", None)
        cfg.update(target)
    with exclusive(root / "archive.lock"), tempfile.TemporaryDirectory(dir=root) as work:
        if args.restore:
            restore(cfg, Path(work), args.restore, args.output, args.nightly)
        else:
            print(backup(cfg, root, Path(work), args.nightly))


if __name__ == "__main__":
    main()
