# BrewFS central S3 read cache (nginx)

## What it is

A read-through cache in front of BrewFS's S3-compatible object store
(RustFS/MinIO/S3), shared by all clients. BrewFS object blocks are immutable,
so cached GET/HEAD responses can use long TTLs. PUT/DELETE pass through.

```
Windows brewfs-winfsp ──S3──► nginx proxy_cache (NVMe) ──S3──► RustFS/MinIO
Linux brewfs mount    ──S3──►        (same endpoint)
```

## 1. Object store

Run RustFS / MinIO on the Linux server (this directory assumes `127.0.0.1:9000`
and bucket `brewfs-data`). Make sure the bucket exists.

## 2. Cache node

```bash
sudo apt-get install -y nginx
sudo mkdir -p /var/cache/brewfs-s3
# adjust proxy_pass (upstream) and max_size in the copy below
sudo cp nginx.conf /etc/nginx/conf.d/brewfs-s3-cache.conf
sudo nginx -t && sudo systemctl reload nginx
```

- Put `/var/cache/brewfs-s3` on local NVMe, not on NFS/CIFS.
- Size `max_size` to 1.5-2x the hot working set; 1-2 TB is a reasonable start.
- If the upstream is not on the same host, change `proxy_pass` and consider
  keeping the `Host` header intact for S3 SigV4.
- Redis for metadata is unchanged: clients still connect to it directly
  (e.g. `redis://meta-server:6379/0`).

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

WinFsp kernel-level attribute caching is enabled by the current client
(FileInfoTimeout=5s, VolumeInfo/Security=10s), while DirInfoTimeout remains 0
(non-zero caused truncated large-directory listings with the current adapter).

## 4. Verify

```bash
# cache status from response header when calling the proxy
curl -sI http://cache-node:9002/brewfs-data/chunks-v2/1/0 | grep -i x-cache-status
# hit/miss statistics from nginx log
grep -o 'cache=[A-Z]*' /var/log/nginx/brewfs-s3-cache.log | sort | uniq -c
# cache footprint
du -sh /var/cache/brewfs-s3
```

Expected: the first client read of an object/range is `cache=MISS`, subsequent
reads by any client are `cache=HIT`.

### SigV4 pitfalls (validated with RustFS 1.0.7)

Nginx's proxy cache changes signed requests in two ways:

- It converts a cached **HEAD** into **GET** upstream → RustFS returns
  `SignatureDoesNotMatch`. This config routes HEAD through the uncached
  `@head_passthrough` location.
- On a cache miss for a **Range** GET it can drop the Range header → RustFS
  reports `missing signed header: range`. This config explicitly forwards
  `proxy_set_header Range $http_range;` and includes the Range in the cache key.

Validated with RustFS 1.0.7 built from source:

- boto3 → nginx → RustFS: PUT 200; GET `MISS` then `HIT`; HEAD 200 (passthrough);
  Range GET 206 `MISS` then `HIT`.
- BrewFS Linux FUSE S3 backend through the cache (client B cold local cache,
  client C separate warm local cache, 64 MiB + 50 files, 117 GETs):
  - B: 117 `MISS`, 0.265 s, SHA-256 match.
  - C: 117 `HIT`, 0.150 s, SHA-256 match.

## 5. Cache invalidation / volume reset

Object keys are only unique within a volume's lifetime; a recreated volume may
reuse the same `chunks-v2/...` keys, so stale central cache entries must not be
reachable. Choose one of:

1. **Per-volume credentials (recommended, automatic):** give each volume/tenant
   its own S3 access key. The nginx config extracts the SigV4 access key id from
   the `Authorization` header and includes it in the cache key. When a volume is
   deleted and recreated, issue a new access key; old entries can no longer be
   hit. Client configs only carry the credentials, no cache code changes.
2. **Unique bucket per volume:** never reuse a bucket name for a recreated
   volume (e.g. `brewfs-<uuid>`). The bucket is part of the URI/cache key.
3. **Manual purge:** `sudo ./purge.sh` stops nginx, removes the cache directory,
   and restarts nginx. Use it if credentials and bucket are reused.

Also clear every client's local cache root (`cache.root`) when resetting a
volume, or give each mount/volume a distinct local cache root. The central
cache cannot invalidate local client caches.

### Multi-user upload check (2026-12-15)

Eight Windows WinFsp clients (separate users/drives/local cache roots) uploaded
the full 17,683-file dataset into different directories of one newly-created
bucket (`brewfs-scale-20261215`):

- Upload traffic was PUT only (17,683 PUTs, 0 GETs): writes do not populate or
  invalidate the read cache. New object keys therefore need no cache purge.
- Reading a freshly uploaded file with one fresh local cache gave GET
  `MISS`, then reading it from a second client with another fresh local cache
  gave `HIT`; SHA-256 matched the source.
- Two buckets with the same object key and different content both returned
  their own content (`MISS` then `HIT`), confirming the bucket is part of the
  cache namespace. No cross-bucket hits occurred.
- Aggregate upload throughput saturated around four clients at about
  64–67 MB/s; the server-side RustFS disk small-I/O path was the main
  bottleneck (nginx and Redis used only ~0.17 and ~0.28 CPU cores at eight
  clients). See `doc/operations/winfsp-upload-scaling.md` for details.

The same reset rules apply as above: use a new bucket or rotated per-volume
access key for a recreated volume, and clear/isolate every client's local
cache root. Do not reuse both the old bucket and old S3 access key without
purging.

### Do we need this cache at all?

The proxy cache only caches GET. PUT/DELETE/HEAD are not cached, so the cache
does not help upload throughput. A direct-to-RustFS comparison with eight
Windows WinFsp clients uploading the small-file dataset gave about 66.8 MB/s
client-visible with warm source caches versus 63.9–64.1 MB/s through nginx
(nginx CPU only ~0.17 core). Upload-heavy deployments can therefore point
clients straight at RustFS (`--s3-endpoint http://rustfs:9000`) and drop this
cache plus its invalidation logic. Keep the cache when many clients read the
same cold objects (the read-side tests measured ~75% GET hits).

Large-file upload benchmarks need care: with eight clients each writing a
1 GiB file, robocopy reported completion in 7.57 s but remote PUTs continued
until 86.04 s, so the durable aggregate was about 95.2 MB/s, not the
client-visible multi-GB/s. Measure remote completion (or use an explicit
fsync/FlushFileBuffers barrier) before using upload numbers for capacity
planning. The server-side disk write path remained the limiting resource.

## 6. Notes / limits

- **The cache key includes the access key id from Authorization and the bucket
  in the URI**; two volumes using the same bucket *and* same S3 access key are
  not isolated. Give each volume a unique bucket or access key (or purge the
  cache) before recreating a volume. Host header also participates in the key,
  so use a stable endpoint hostname.
- The cache key includes the `Range` header (BrewFS reads blocks with Range
  GET). Random access patterns can create several entries per object; a future
  version should cache whole objects and slice locally.
- A single nginx node is a single point of failure. For HA, run one cache node
  per S3/rack and shard clients by key, or fall back to S3 directly.
- S3 credentials are carried by each client and replayed by nginx; for a
  centralized credential model the cache node would need to re-sign requests.
