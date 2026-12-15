# BrewFS 中央缓存架构设计

> 日期：2026-12-14　分支：`feature/winfsp`
> 目标：多个 Windows WinFsp 客户端共享 Linux 侧的中央缓存，降低重复的元数据/对象访问，支持更长的缓存 TTL。

## 1. 现状与问题

BrewFS 的共享状态在 Linux 侧：元数据后端（Redis/PG/etcd/TiKV）与对象存储（RustFS/MinIO/S3）。
每个客户端进程（Linux FUSE 或 Windows `brewfs-winfsp`）都自带两级本地缓存：

1. **元数据缓存（进程内）**：inode/path 属性缓存 + 可选 open-file 属性缓存；
2. **数据缓存（本机磁盘/内存）**：读缓存、写回缓存（`cache.root`、memory/SSD 预算）。

问题：

- 每个 Windows 客户端都是**独立冷启动**：第一个用户打开某批文件后，其他客户端仍要从 S3 重新拉取；
- 首次打开/枚举大量小文件时，元数据往返（Redis）和对象读取（S3）叠加，延迟明显；
- 客户端各自配置 meta URL / data-dir / cache root，运维上分散；
- 默认元数据 TTL 很短（Redis 500ms），而很多场景是读多写少，可以放宽。

## 2. 目标架构：客户端 L1 + 服务端 L2 中央缓存

```
┌───────────────────────────── Windows ─────────────────────────────┐
│  brewfs-winfsp.exe（每个客户端一个进程）                              │
│   ├─ L1 元数据缓存：inode/path TTL、open-file cache（可调）           │
│   ├─ L1 数据缓存：本地 NVMe/内存读缓存 + 写回缓存                      │
│   └─ S3 客户端 ──► (S3 endpoint) ──────────────────────────────┐    │
└───────────────────────────────────────────────────────────────┼────┘
                                                                │ HTTP (S3)
┌───────────────────────────── Linux ───────────────────────────▼────┐
│ 中央 S3 读缓存（nginx proxy_cache / 后续自研 cache gateway）           │
│   ├─ NVMe 缓存盘（例如 1–4 TB）                                      │
│   ├─ GET/HEAD 读穿缓存，PUT/DELETE 透传                               │
│   └─ 可横向扩展多缓存节点（按 bucket/key 分片 / LVS 哈希）              │
│                              │                                     │
│ 对象存储（RustFS / MinIO / S3）─── 元数据（Redis 主）                 │
└────────────────────────────────────────────────────────────────────┘
```

### 2.1 为什么缓存放在 Linux 服务端，而不是每个 Windows 客户端

| 方案 | 优点 | 缺点 |
|---|---|---|
| 纯客户端本地缓存（现状） | 实现简单，命中时最快 | 每个客户端冷启动都要回源；多客户端重复读 S3；磁盘碎片化 |
| 中央 S3 读缓存（推荐） | 所有 Windows 客户端共享热数据；回源一次、多次命中；集中运维/扩容；长 TTL 安全 | 多一跳网络（同机房/同局域网 <1ms）；需要缓存节点可用性 |
| 把 S3 桶本身当缓存 | 无需额外组件 | 没有意义：仍然走 S3 网络，且多一次复制/存储成本 |

结论：**需要缓存，但不是"用 S3 当缓存"，而是在 S3 前面放一个 NVMe 读穿缓存层**。
S3 桶只做持久层；中央缓存节点做热数据层（L2）。

### 2.2 元数据：中央 Redis + 客户端长 TTL

- 元数据主库：Redis（内存型，天然是中央缓存/主存储）；SQL 类后端建议用 Redis 做元数据层，或至少把 TTL 调长；
- 客户端 L1 元数据 TTL 默认提高：
  - `BREWFS_META_CACHE_TTL_MS`（默认 `5000`）：inode/path 属性缓存 5 秒（原来是 Redis 后端默认 500ms）；
  - `BREWFS_OPEN_FILE_CACHE_TTL_MS`（默认 `30000`，容量 `65536`）：已打开文件的只读属性缓存 30 秒；
  - Windows WinFsp 内核缓存：当前已启用**文件属性缓存**（`FileInfoTimeout=5s`、
    `VolumeInfoTimeout=10s`、`SecurityTimeout=10s`；通过当前 `FSP_FSCTL_VOLUME_PARAMS` 布局和
    有效位设置），`DirInfoTimeout` 仍保持 0。实测 `DirInfoTimeout` 非零时大目录枚举会截断
    （WinFsp 缓存路径与当前 `read_directory` 适配器不兼容），详见 `winfsp.md`；
  - 与 Linux FUSE 的 `BREWFS_CACHE_TTL_MS` 保持同一套思路：读多写少可更长，协作编辑场景调短。
- **一致性权衡**：多个客户端并发写同一文件时，其他客户端最多可能看到
  `TTL` 时间内的旧属性/旧目录项（BrewFS 当前 `watch_invalidation=false`）。建议：
  - 文件服务/文档协作：保持 1–5 秒；
  - 备份、资料库、只读分发：可调到 30–60 秒；
  - 关键写后读场景：通过配置降低 TTL 或避免多个写客户端。

### 2.3 数据：中央 S3 读穿缓存（推荐 nginx proxy_cache）

BrewFS 的对象块按 slice/block 唯一 key 写入，正常写入/覆盖不会复用旧 key（**需与存储实现确认**：
若某对象 key 会被原地覆盖，则必须缩短 TTL 或做失效通知）。在这个前提下读缓存不需要
失效通知，TTL 可以设得很长（如 1 小时到 24 小时，按磁盘容量和回源压力调）。

```nginx
map $http_authorization $brewfs_s3_access_key {
    ~*Credential=([^/]+)/ $1;
    default "";
}
proxy_cache_path /var/cache/brewfs-s3 levels=1:2 keys_zone=brewfs_s3:64m
                 max_size=2t inactive=12h use_temp_path=off;

server {
    listen 0.0.0.0:9002;
    client_max_body_size 0;           # 让 BrewFS 决定对象大小，不设 nginx 上限
    error_page 418 = @head_passthrough;
    location / {
        if ($request_method = HEAD) { return 418; }  # nginx 缓存会把 HEAD 改 GET，绕过
        proxy_pass http://rustfs:9000;
        proxy_http_version 1.1;
        proxy_request_buffering off;   # 大对象直传，不落 nginx 临时盘
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
        proxy_set_header Host $http_host;
        proxy_set_header Connection "";
        proxy_set_header Range $http_range;          # 缓存 MISS 时 nginx 默认会丢 Range
        proxy_cache brewfs_s3;
        proxy_cache_methods GET;       # 写请求透传，不缓存
        # 注意：BrewFS 读块使用 Range GET；把 Range 与 access key 都计入 key
        proxy_cache_key "$request_method $scheme://$host$request_uri $http_range $brewfs_s3_access_key";
        proxy_cache_valid 200 206 1h;
        proxy_cache_lock on;           # 防止并发回源同一个对象
        proxy_cache_lock_timeout 60s;
        proxy_cache_use_stale error timeout updating http_500 http_502 http_503 http_504;
        proxy_ignore_headers Cache-Control Expires Set-Cookie;
        add_header X-Cache-Status $upstream_cache_status always;
    }
    location @head_passthrough {
        proxy_pass http://rustfs:9000;
        proxy_http_version 1.1;
        proxy_set_header Host $http_host;
        proxy_set_header Connection "";
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
    }
}
```

客户端只需把 S3 endpoint 指向缓存节点：

```powershell
brewfs-winfsp.exe mount Z: `
  --data-backend s3 --s3-bucket brewfs-data `
  --s3-endpoint http://cache-node:9002 `
  --s3-region us-east-1 --s3-force-path-style true `
  --s3-disable-payload-checksum true `
  --meta-backend redis --meta-url redis://meta-server:6379/0
```

注意：

- `proxy_cache_valid 200 206 1h` + `proxy_cache_key` 包含 `$http_range` 是当前实现的关键
  （BrewFS 的块读取使用 Range GET；不带 Range 的 key 会把不同范围混在一起）。
  更优的后续方案是让缓存层"按完整对象缓存、本地切片返回"，减少 Range 变体的缓存碎片；
- **SigV4 兼容（已用 RustFS 1.0.7 验证）**：nginx 的 proxy cache 会 (1) 把 HEAD 请求以 GET
  发往上游、(2) 在 Range 请求缓存 MISS 时丢掉 Range 头；两者都会让 RustFS 报
  `SignatureDoesNotMatch` / `missing signed header: range`。当前配置用 `error_page 418` +
  `@head_passthrough` 让 HEAD 跳过缓存，并用 `proxy_set_header Range $http_range` 强制转发
  Range；`proxy_cache_methods` 只需 GET；
- 客户端 S3 凭据通过环境变量提供（`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`），
  在非 EC2 环境建议同时 `AWS_EC2_METADATA_DISABLED=true`，避免访问 `169.254.169.254` 超时；
- 缓存节点高可用：单节点先用（同机房延迟低、命中率高）；规模大时用多节点 + 按 key 哈希
  （或客户端分组），每节点独立 NVMe；不建议多个 nginx 共享同一个 cache 目录；
- `max_size` 建议为热工作集的 1.5–2 倍；10 TB 卷可按 1–2 TB NVMe 起步。

### 2.4 卷重建与缓存失效（实测发现）

本次测试在清空 Redis + S3 并重建卷后，虽然 S3 对象已全部重写，但 nginx 缓存目录里仍保留了上一个卷的
对象响应。新卷重新使用了相同的对象 key（`chunks-v2/<slice>/<offset>`），于是客户端读到了**旧卷的
数据**（同一 key 命中旧缓存）。清空 nginx 缓存与客户端本地缓存后读取恢复正常。

因此：

- "对象不可变"只在**一个卷的生命周期内**成立，不代表跨卷/卷删除重建后 key 仍然唯一；
- 删除/重建卷时必须让旧缓存不可达。当前实现提供三种做法：
  1. **每卷独立 S3 凭证（推荐，自动）**：nginx 从 SigV4 `Authorization` 头提取 access key id
     并加入 cache key；卷重建时轮换为该卷新生成的 access key，旧缓存条目不会再被命中；
  2. **每卷唯一 bucket/prefix**：重建卷时不复用 bucket 名（如 `brewfs-<uuid>`），
     URI 不同即天然隔离；
  3. **手动清缓存**：使用 `deploy/s3-cache/purge.sh`（停止 nginx → 清缓存目录 → 重启），
     适用于无法轮换凭证/复用 bucket 的场景；
- 客户端本地缓存（`cache.root`）无法由中央缓存失效，需要按卷隔离或在卷重建时清理；
  建议把 `cache.root` 配成包含卷名/租户名的独立目录。

### 3.1 Windows WinFsp + s3rver（2026-12-14）

环境：WSL Linux 上 `s3rver`（S3 兼容测试服务，9000 端口）+ nginx proxy_cache（9002 端口）；
Windows 客户端 `brewfs-winfsp`，Redis 元数据（`172.30.252.28:16379`）。

| 步骤 | 结果 |
|---|---|
| 客户端 A 通过缓存 S3 上传 1 个 8 MiB + 50 个小文件 | S3 对象 156 个 / 8.9 MB；PUT 200（写透传） |
| 客户端 B（独立本地缓存目录 `D:\winfsp-cache-b`）读 51 个文件 | nginx 105 次 GET 全部 `MISS` → 填充缓存 104 项 / 17 MB；耗时 0.58 s |
| 客户端 C（另一独立缓存目录 `D:\winfsp-cache-c`）读同一批文件 | nginx **105 次 GET 全部 `HIT`**；耗时 0.34 s（约 1.7× 加速） |
| 客户端 A 上传 64 MiB 对象（`big64.bin`） | S3 侧 204 个对象 / 74 MB（s3rver 测试盘） |
| 冷客户端（`D:\winfsp-cache-cold`）读 64 MiB | nginx 16 次 GET `MISS` → 缓存增长到 120 项 / 82 MB；0.23 s（约 278 MiB/s） |
| 暖客户端（另一独立本地缓存目录 `D:\winfsp-cache-warm`）读同一 64 MiB | nginx 16 次 GET 全部 `HIT`；0.14 s（约 457 MiB/s，1.6× 加速） |

多个**不同 Windows 客户端进程**（不同本地缓存目录）在冷读后共享了同一个中央缓存，
第二次读取无需再回源 s3rver。

### 3.2 RustFS 1.0.7 验证（2026-12-15，Linux FUSE 客户端）

RustFS 1.0.7 从源码构建（release，单个数据目录）。nginx 配置加入 HEAD 直通与
`proxy_set_header Range $http_range` 后，通过缓存访问 RustFS 验证：

| 步骤 | 结果 |
|---|---|
| boto3 PUT → GET×2 → HEAD → Range GET×3，通过 nginx→RustFS | PUT 200；GET 200 `MISS`→`HIT`；HEAD 200（直通）；Range 206 `MISS`→`HIT`（修复前 GET Range 返回 403 / `missing signed header: range`） |
| Linux FUSE 客户端 B（冷本地缓存）读 64 MiB + 50 文件 | nginx **117 次 GET 全部 `MISS`**；0.265 s；SHA-256 一致 |
| Linux FUSE 客户端 C（另一独立冷本地缓存）读同一批 | nginx **117 次 GET 全部 `HIT`**；0.150 s；SHA-256 一致 |

> 说明：3.2 节是 Linux FUSE 客户端对 RustFS 的验证。Windows WinFsp 与 RustFS 的组合已在
> 管理员权限会话中补测，见 3.3 节。

### 3.3 Windows WinFsp + RustFS（2026-12-15，管理员会话）

在管理员权限下使用 WinFsp 客户端直连同一 RustFS/nginx 中央缓存/Redis 环境重跑：

| 场景 | 结果 |
|---|---|
| 单客户端 WinFsp + RustFS/nginx 复制完整数据集（17,683 文件 / 1,789.7 MB） | 两次测量 67.3–89.9 s，19.9–26.6 MB/s，197–263 files/s（源页缓存冷热差异；最终二进制 67.3 s）；目标 17,683 文件 / 1,876,687,108 字节，完全一致；QY70 大目录 3,168 条全部列出 |
| 4 个独立 WinFsp 客户端并发读同一 5,894 文件 / 625.6 MB 目录（先清空 nginx 缓存和客户端本地缓存） | 71.0 MB/s 聚合，701 files/s，wall 33.61 s；4 个客户端逐文件 SHA-256 树哈希一致；nginx 47,152 次 GET 中 **35,364 HIT (75.0%)**、11,788 MISS (25.0%) |
| 3 个独立 WinFsp 客户端（editor/maintainer/maintainer 角色）并发写 17,683 文件（硬链接分片，各约 625 MB） | wall 30.64 s，58.4 MB/s 聚合，577 files/s；三个分片逐文件 SHA-256 树哈希与源一致 |

说明：并发写测试暴露并修复了 WinFsp 适配器的一个问题——`FILE_WRITE_ATTRIBUTES` 等仅属性访问
此前被映射成 POSIX 数据写打开，导致 robocopy 在 0444 文件上改属性失败（Error 5）。现在属性访问
与数据读写访问分开映射，详见 `doc/operations/winfsp-concurrency.md`。

### 3.4 多用户并发上传扩展与缓存失效验证（2026-12-15）

在 Windows 上以 8 个独立用户/独立 `cache.root` 的 WinFsp 客户端，将完整 17,683 文件 /
1,789.7 MB 数据集按字节切成 8 份，分别上传到同一新卷（新 bucket
`brewfs-scale-20261215`、Redis DB7）的不同目录：

| 指标 | N=1 | N=2 | N=4 | N=8 |
|---|---:|---:|---:|---:|
| 聚合吞吐 | 23.8 MB/s | 42.9 MB/s | 63.8–67.5 MB/s | 63.9–64.1 MB/s |
| 单用户吞吐 | 23.8 MB/s | 21.4 MB/s | 16–18 MB/s | 8.0–8.4 MB/s |
| host CPU | 25.8% | 35.5% | 46–47% | 49.5–50.0% |
| WSL CPU | 4.8% | 8.2% | 13–14% | 14.5–14.6% |
| RustFS CPU | 0.60 核 | 1.12 核 | 2.09–2.24 核 | 2.24–2.29 核 |
| nginx CPU | 0.06 核 | 0.10 核 | 0.16–0.17 核 | 0.17 核 |
| Redis CPU | 0.10 核 | 0.18 核 | 0.26–0.28 核 | 0.28–0.29 核 |

- 8 个用户并发上传全部成功，目标树逐文件 SHA-256 与源一致；聚合吞吐在约 4 个并发用户时饱和，
  单用户吞吐随用户数增加被摊薄。主要瓶颈定位在服务端 RustFS 的磁盘小写/同步 I/O 路径
  （WSL 磁盘 busy-time 高、iowait 升高；原始 TCP 与顺序写带宽充足，但 4 KiB 同步写约 1,047 IOPS）。
- 上传期间 nginx 仅收到 PUT（N=8 为 17,683 次），GET=0：PUT 不写入读缓存。上传后用全新本地缓存
  读取新文件：第一次读 `MISS`，换一个客户端/本地缓存再读 `HIT`，内容哈希正确。
- 两个 bucket 写入同一 key、不同内容时，经 nginx 读取均先 `MISS` 后 `HIT` 且内容不串，
  确认 bucket 是 cache key 的一部分；本测试卷使用全新 bucket，旧卷缓存条目不可达。
- 卷删除/重建继续遵循第 2.4 节：新 bucket 或轮换 per-volume access key；客户端使用独立/清空后的
  `cache.root`，`purge.sh` 作为手动兜底。flat 卷在复用同一 bucket/access key 且未清理缓存时
  仍可能复用 slice id，必须避免这种组合。

完整测试方法、原始诊断和缓存策略验证见 `winfsp-upload-scaling.md`。

补充（2026-12-15 大文件与直连对照）：

- 上传不经过读缓存；直连 RustFS（不经 nginx）小文件 N=8 的客户端可见吞吐约 66.8 MB/s，
  与经 nginx 的 63.9–64.1 MB/s 基本一致，说明 nginx 缓存不是上传瓶颈。若部署以上传为主且
  客户端主要读自己刚写入的数据，可以直接连 RustFS，省掉中央缓存及其失效逻辑；多客户端共享冷
  数据读多时仍建议保留 nginx 读缓存（之前 4 客户端并发读的 GET 命中率约 75%）。
- 大文件端到端测试发现客户端可能先于远程 PUT 完成而返回：**8 个客户端** × 1 GiB 的 robocopy
  时间 7.57 s，但远程 PUT 持续到 86.04 s 才结束，**该 8 客户端争用 + 排空场景**的端到端持久
  聚合吞吐约 95.2 MB/s（8 个 1 GiB 源文件为测试前刚生成的硬链接，处于页缓存热状态）。不能只按
  客户端完成时间估算上传容量；在该并发场景下服务端持久写入路径是聚合吞吐限制。
- 单客户端对照（2026-12-15，经 nginx 9002 → RustFS 1.0.7）：1 GiB 单文件远端 PUT 完成窗口
  2.059 s（257 PUT / 514 对象 / 1,073,907,975 B，≈521.5 MB/s）；100 个小文件整批远端窗口
  0.343 s（≈150.5 MB/s）。因此约 95.2 MB/s 不是单客户端或服务端固定上限；上传窗口内只有 PUT，
  不经过读缓存，中央缓存不是该瓶颈。完整条件见 `winfsp-upload-scaling.md` 第 11 节。

上传监控与异步取消见 `winfsp-upload-monitor.md`；常驻服务见 `winfsp-service.md`。

> 限制说明：
> - 3.1 节是 s3rver 数据，3.2 节是 Linux FUSE+RustFS 数据，3.3/3.4 节是 Windows WinFsp+RustFS
>   数据；不同场景的吞吐数字不要直接混用；
> - 完整 17,683 文件的 S3+缓存写入已验证；并发读取压测覆盖 5,894 文件 / 625.6 MB，尚未对
>   17,683 全量做并发冷读/暖读和长/短 TTL 对照；
> - 元数据 TTL 参数（5 s / 30 s）已编译进 Windows 客户端并验证挂载可用；完整数据集写入结果来自
>   开启后的最终版本，但尚未做长 TTL 与短 TTL 的严格对照实验；
> - "对象块不可变"是长 TTL 缓存的前提，需要与 BrewFS slice/block 实现确认 key 不复用；
>   若存在原地覆盖的对象 key，则应缩短 TTL 或在缓存层做失效。

## 4. 运维与部署

- 缓存节点：Linux，独立 NVMe，目录 `/var/cache/brewfs-s3`（放 SSD），同机部署 nginx；
- 缓存配置：见 `deploy/s3-cache/nginx.conf` 与 `deploy/s3-cache/README.md`；
- 客户机：只安装 `brewfs-winfsp.exe` + WinFsp 运行时；配置可统一为一份 YAML：
  ```yaml
  data:
    backend: s3
    s3:
      bucket: brewfs-data
      endpoint: http://cache-node:9002
      region: us-east-1
      force_path_style: true
      disable_payload_checksum: true
  meta:
    backend: redis
    redis:
      url: redis://meta-server:6379/0
  cache:
    root: C:/ProgramData/brewfs/cache   # 每台机器/每个客户端独立
  ```
- 监控：
  - nginx access log 的 `X-Cache-Status`（HIT/MISS/EXPIRED/UPDATING）；
  - 缓存目录使用率、命中率、回源带宽（S3 出口）；
  - Redis 延迟/命令数、WinFsp 客户端 p99 延迟；
- 安全：
  - 缓存节点只信任内网；S3 凭据仍由客户端携带（或后续改为在缓存层统一签名/鉴权）；
  - 生产 S3 endpoint 走 HTTPS 时需要为 nginx 配置 TLS 或放行 HTTP 内网段。

## 5. 风险与后续

- **多客户端写一致性**：元数据 TTL 变长会放大跨客户端旧读窗口，写多场景需调短；
  后续可做基于 Redis pub/sub 的客户端缓存失效（BrewFS 目前 `watch_invalidation=false`）；
- **Range 缓存碎片**：当前 `$http_range` 进 key，随机读会产生多个缓存条目；
  后续在缓存层改为整对象缓存 + 本地 range 响应；
- **缓存节点单点**：单缓存节点故障时客户端直连 S3（需 fallback 配置）或部署双节点；
- **S3 鉴权透传**：当前是客户端直接签名、nginx 透传；若后续缓存层做鉴权/凭证托管，需要重新签名；
- 完整 17,683 文件并发冷读/暖读与 TTL 对照实验待补（完整数据集写入与 5,894 文件并发读已验证）；
