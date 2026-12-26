# BrewFS S3 passthrough with nginx

The supplied proxy forwards every request to RustFS/MinIO for authentication
and authorization. An access key ID identifies a signer but cannot verify the
signature or current permissions. The proxy explicitly disables shared response
caching, including inherited caches. Repeated reads reach the object store.
Direct S3 connections are also supported.

## 1. Object store

Run RustFS or MinIO on the Linux server (the template uses `127.0.0.1:9000`)
and create the bucket. This example uses `brewfs-data`.

## 2. Proxy node

Adjust the upstream and listener for your deployment. The example uses HTTP
on an isolated network. Configure TLS before using it in production.

```bash
sudo apt-get install -y nginx
sudo cp nginx.conf /etc/nginx/conf.d/brewfs-s3-cache.conf
sudo nginx -t && sudo systemctl reload nginx
```

Keep the original Host header and request URI for SigV4. Clients still contact
the metadata service directly.

## 3. Clients

Windows `brewfs-winfsp.exe`:

```powershell
$env:AWS_ACCESS_KEY_ID="..."
$env:AWS_SECRET_ACCESS_KEY="..."
$env:AWS_REGION="us-east-1"
$env:AWS_EC2_METADATA_DISABLED="true"
brewfs-winfsp.exe mount Z: `
  --data-backend s3 --s3-bucket brewfs-data `
  --s3-endpoint http://cache-node:9002 `
  --s3-force-path-style true --s3-disable-payload-checksum true `
  --meta-backend redis --meta-url redis://meta-server:6379/0
```

Linux `brewfs mount` uses the same `--data-backend s3 --s3-endpoint` arguments.

Longer metadata caching on the client (optional):

```powershell
$env:BREWFS_META_CACHE_TTL_MS="5000"           # inode/path cache, default 5 s
$env:BREWFS_OPEN_FILE_CACHE_TTL_MS="30000"     # open-file attribute cache, default 30 s
```

WinFsp defaults to FileInfoTimeout=0 to avoid stale sizes after peer truncation.
VolumeInfoTimeout is 10s. Persistent Redis DACLs use SecurityTimeout=0.
DirInfoTimeout remains 0
(non-zero caused truncated large-directory listings with the current adapter).

## 4. Verify and upgrade

With an authorized S3 client, read the same object twice and check HEAD and
Range GET. Expect the original bytes, HTTP 206 for a valid range and
`X-Cache-Status: BYPASS` on each response. Check that the access log records
an upstream status for each request. Run `bash check.sh` for offline checks.

Replace the old configuration and verify that no other location serves the
legacy cache. The new template never reads or writes the old cache directory.
`purge.sh` is a compatibility notice. It rejects path arguments and never
changes files or service state. Retire old cache data using the host's normal
storage maintenance process after confirming ownership and that all workers
have stopped using it.

Use a new bucket and a separate local `cache.root` for each new volume. Drain
pending writes before retiring a client cache. Historical cache hit rates in
the benchmark notes apply only to the former experimental configuration.
