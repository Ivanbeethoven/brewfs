# Windows WinFsp 多客户端并发上传扩展测试（2026-12-15）

## 1. 目标

使用多个 Windows WinFsp 客户端（每个客户端一个独立用户、独立盘符、独立本地缓存）并发上传到
同一 BrewFS/RustFS 卷的不同目录，回答：

- 上传并发数从 1 增加到 8 时，吞吐如何变化？
- 当前环境的性能拐点/瓶颈在哪里？
- 能支持多少个用户同时上传？
- 多用户上传场景下的缓存失效策略是否设置正确、是否会导致陈旧读？

## 2. 环境

- Windows 主机：Intel i7-14700，20 核 / 28 逻辑处理器，64 GB RAM；管理员会话。
- WSL Ubuntu-26.04：28 vCPU、54 GB 可见内存。
- 服务端（WSL）：
  - RustFS 1.0.7，9000 端口，数据目录 `/var/tmp/rustfs-data`，位于 `/dev/sdd`（1 TB ext4）。
  - nginx proxy_cache，9002 端口，缓存目录 `/var/tmp/s3-cache/data`。
  - Redis 8.0.5，16379 端口。
- 新卷：bucket `brewfs-scale-20261215`，Redis DB7，Linux FUSE 创建 0777 的 `/shared` 目录。
  该 bucket 是全新的，未使用过任何历史缓存命名空间。
- 客户端：8 个 `brewfs-winfsp.exe` 进程（scale1..scale8，测试用户，role=editor），
  挂载到 `F:` 到 `M:`，每个进程一个独立 `cache.root`（`D:\winfsp-user-cache\scaleN`）。
- 内核缓存：默认 `mode=full`（FileInfo 5 s，DirInfo 0）。

测试用户与目录：

| 客户端 | 盘符 | 用户 | 角色 |
|---|---|---|---|
| 1 | F: | scale1 | editor |
| 2 | G: | scale2 | editor |
| 3 | H: | scale3 | editor |
| 4 | I: | scale4 | editor |
| 5 | J: | scale5 | editor |
| 6 | K: | scale6 | editor |
| 7 | L: | scale7 | editor |
| 8 | M: | scale8 | editor |

目标都是各自独立目录：`/<drive>:\shared\scale-<tag>-u<N>`，没有同目录写冲突。

## 3. 负载与测试方法

- 数据源：`D:\qy-unpacked\qy-steel-full-delivery-20261127`，17,683 文件 / 1,789.7 MB。
- 用 NTFS 硬链接按文件大小贪心切成 8 个互斥子集，每个客户端上传一个子集：

| 客户端 | 文件数 | 字节数 |
|---|---:|---:|
| client1 | 2,140 | 234,585,881 |
| client2 | 2,178 | 234,586,008 |
| client3 | 2,317 | 234,585,961 |
| client4 | 2,150 | 234,585,794 |
| client5 | 2,192 | 234,585,774 |
| client6 | 2,326 | 234,585,931 |
| client7 | 2,188 | 234,585,985 |
| client8 | 2,192 | 234,585,774 |
| **合计** | **17,683** | **1,876,687,108** |

- 每个 N 运行启动 N 个 robocopy 进程并发上传；客户端进程在全部运行期间一直挂载。
- 计时：从启动第一个 robocopy 到最后一个 robocopy 退出。
- 资源采样：
  - Windows 主机总 CPU：`Get-Counter '\Processor(_Total)\% Processor Time'`，约 1 s 采样一次。
  - WSL CPU/iowait、RustFS/nginx/Redis 进程 CPU、磁盘读/写、网络、内存：0.5 s 采样一次。
  - 每客户端 WinFsp 进程 CPU 用运行前后 `TotalProcessorTime` 差值；robocopy 取其进程 CPU 时间。
  - Redis 命令速率由 `INFO stats` 的 `total_commands_processed` 前后差值计算。
- 正确性：目标文件数/字节数与源一致；对 n8b 的每个目标子树计算“排序相对路径 + 每文件
  SHA-256”的树哈希，与源子树比较。

## 4. 结果

### 4.1 上传统计

每个 N 的第一次运行（另有 N=4 / N=8 复测）：

| N | wall | 聚合吞吐 | 文件速率 | 单用户吞吐 | host CPU 平均 | WSL CPU 平均 | RustFS 平均核 | nginx 平均核 | Redis 平均核 | WSL 磁盘写 | Redis 命令/s |
|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | 9.40 s | 23.80 MB/s | 227.7/s | 23.8 MB/s | 25.83% | 4.79% | 0.597 | 0.058 | 0.102 | 35.0 MB/s | 5,129.9 |
| 2 | 10.44 s | 42.86 MB/s | 413.6/s | 21.43 MB/s ×2 | 35.50% | 8.17% | 1.115 | 0.099 | 0.176 | 57.2 MB/s | 9,318.2 |
| 4 | 13.26 s | 67.49 MB/s | 662.5/s | 16.87–18.16 MB/s | 47.36% | 14.29% | 2.238 | 0.174 | 0.279 | 78.4 MB/s | 14,907.8 |
| 8 | 27.92 s | 64.10 MB/s | 633.3/s | 8.01–8.35 MB/s | 49.48% | 14.53% | 2.236 | 0.170 | 0.290 | 82.5 MB/s | 14,257.0 |

复测：

| 运行 | wall | 聚合吞吐 | 单用户吞吐 | host CPU | WSL CPU | iowait | RustFS 核 | 磁盘 util 平均/最高 | WSL 磁盘写 | 文件速率 |
|---|---:|---:|---|---:|---:|---:|---:|---|---:|---:|
| n4b（4 用户） | 14.03 s | 63.78 MB/s | 15.95–18.13 MB/s | 46.15% | 13.05% | 4.29% | 2.086 | 109.1% / 128.9% | 73.7 MB/s | 626.2/s |
| n8b（8 用户） | 28.01 s | 63.90 MB/s | 7.99–8.43 MB/s | 50.01% | 14.64% | 5.78% | 2.288 | 133.1% / 188.0% | 78.4 MB/s | 631.3/s |

说明：

- `磁盘 util` 是 `/proc/diskstats` 中读写 busy-time 之和换算为墙钟占比；由于同设备可同时计入
  读和写耗时，超过 100% 是可能的。这里用于看资源饱和趋势，不等同于单队列利用率。
- 主机 28 逻辑核，`host CPU` 50% 并不代表 CPU 饱和；WSL CPU 14.6% 也不是 CPU 饱和。
- 所有运行中 robocopy 都成功完成（退出码 1 = 有文件复制）；N=8 的所有 8 个客户端在约 28 s
  内完成，未出现连接/权限/元数据错误。
- n8b 的 8 个目标子树逐文件 SHA-256 树哈希全部与对应源子集一致；N=1/2/4/8 所有目标文件数、
  字节数与源一致。
- nginx 日志在每次上传期间只有 PUT：n1=2,140、n2=4,318、n4=8,785、n8=17,683 次 PUT，均等于
  文件数；上传期间 GET=0。上传不经过读缓存（写请求不缓存）。

### 4.2 原始资源诊断

为判断瓶颈是否在 CPU / nginx / Redis / 网络，额外测试：

| 诊断 | 结果 |
|---|---|
| Windows → WSL 原始 TCP 发送（1 GiB 零数据） | 0.82 s，约 **1,251 MiB/s**；网络本身远高于上传吞吐 |
| WSL 磁盘 `/dev/sdd` 1 GiB 顺序写 + fdatasync | 0.534 s，约 **2.0 GB/s**；顺序带宽充足 |
| WSL 磁盘 `/dev/sdd` 4 KiB 同步写（`oflag=dsync`，4,000 次） | 3.82 s，约 **4.3 MB/s / 约 1,047 IOPS**；小同步写能力明显较低 |

## 5. 瓶颈分析

1. **吞吐在 4 个客户端附近饱和**：N=1 → 2 → 4 时聚合吞吐大约按 23.8 → 42.9 → 67.5 MB/s 增长；
   N=8 时聚合吞吐不再增长（两次 n8/n8b 约 64 MB/s），单用户吞吐从约 17 MB/s 降到约 8 MB/s。
   重复的 n4b / n8b 结果一致。
2. **不是总 CPU 瓶颈**：host CPU 约 50%（28 逻辑核），WSL CPU 约 14.6%；N=8 时每客户端 WinFsp
   进程合计约 4.6 核 CPU，相比 N=4 的约 4.7 核基本不增长——客户端在等待后端 I/O。
3. **不是 nginx / Redis 瓶颈**：N=8 时 nginx 合计约 0.17 核、Redis 约 0.28 核；
   Redis 命令约 1.4 万次/s，远未到单实例 CPU 极限；nginx 只透传 PUT。
4. **不是网络带宽瓶颈**：Windows ↔ WSL 原始 TCP 发送实测约 1.25 GiB/s；上传饱和时 WSL 网络接收
   约 41 MB/s，远低于该原始网络吞吐能力，网络设备未显示接近其原始带宽上限。
5. **磁盘 I/O 最可疑**：N=8 时 WSL 磁盘 busy-time 平均约 133%（读+写工时）、iowait 平均约 5.8%，
   N=4b 时也已有约 109% busytime / 4.3% iowait；磁盘写入吞吐在 N=4 和 N=8 都停留在
   约 74–82 MB/s。原始顺序写入可达 2 GB/s，但 4 KiB 同步写只有约 1,047 IOPS；测试负载每个文件
   对应一次对象 PUT（约 630–660 文件/s），小同步 I/O/对象落盘路径与观测饱和点吻合，
   **主要瓶颈定位为服务端 RustFS 的磁盘小写/同步 I/O 路径**，而不是 CPU、nginx、Redis 或网络。
   这仍是一个“文件小、对象多”的负载特征；大文件上传尚未做单独对照。

## 6. 能支持多少用户同时上传

在本次硬件和“小文件为主”的负载下：

- **已实测 8 个 Windows 用户同时上传全部成功**，数据逐字节一致；没有失败/重试。
- 聚合上传吞吐在 **约 4 个并发用户** 时达到约 64–67 MB/s 的饱和区间。
- 单用户平均吞吐：
  - 1 用户：约 23.8 MB/s
  - 2 用户：约 21.4 MB/s
  - 4 用户：约 16–18 MB/s
  - 8 用户：约 8 MB/s

因此结论取决于“支持”的 SLA：

- 若要求每个用户至少约 **8 MB/s**：本环境至少支持 **8 个并发上传用户**（已实测）。
- 若要求每个用户约 **16–18 MB/s**：约 **4 个并发上传用户**。
- 若要求接近单用户 24 MB/s：约 1–2 个用户。
- 超过 8 个用户预计不会立即失败，但只会进一步摊薄单用户带宽；本次没有测到 N>8 或更高
  硬件配置下的硬上限。真正的上限由服务端写入能力决定，而不是 Windows 客户端数量。

## 7. 缓存失效策略（已设置并验证）

### 7.1 当前策略

- 中央数据缓存：nginx `proxy_cache`，只缓存 GET 200/206，TTL **1 小时**；
  PUT/DELETE 透传，HEAD 直通。缓存 key 包含：
  - method + scheme + host + 请求 URI（URI 中包含 bucket，因此 bucket 是命名空间的一部分）；
  - `Range`；
  - 从 SigV4 `Authorization` 提取的 S3 access key id。
- 本次测试卷使用全新的 bucket `brewfs-scale-20261215`，与之前所有测试 bucket 不同。
- 每个 Windows 用户/客户端使用独立的 `cache.root`（`D:\winfsp-user-cache\scaleN`）；
  需要强制刷新时重新挂载或清空该目录。
- 普通上传（PUT）不写读缓存；新文件的 object key 属于新的 slice/block，不依赖读缓存失效。
- 卷删除/重建：
  1. **推荐：使用新的 bucket**（本次测试即此策略）；或
  2. 轮换该卷专用的 S3 access key（nginx 缓存 key 自动隔离）；或
  3. 兜底：`deploy/s3-cache/purge.sh` 停 nginx、清缓存目录、重启，同时清空所有客户端本地缓存；
  4. 复用相同 bucket + access key 且不清理缓存时，flat 卷重建后的 slice id 可能从头开始，
     旧缓存对象 key 可能重新可达——**必须避免这种组合**。
- 本地元数据缓存仍是 TTL 失效：`BREWFS_META_CACHE_TTL_MS=5000`、
  `BREWFS_OPEN_FILE_CACHE_TTL_MS=30000`；没有事件推送失效。跨客户端新建文件/目录的可见性
  最多受该 TTL 影响；上传到不同目录时不会与读数据缓存冲突。

### 7.2 本次验证结果

1. **上传不污染读缓存**
   - 全部上传期间 nginx 仅收到 PUT（N=8 时 17,683 次 PUT），无 GET，无缓存 HIT/MISS。
2. **上传后首次读取为 MISS、第二次为 HIT**
   - 上传完成后，重新启动 scale1(F:) 和 scale8(M:) 以获得全新本地缓存；
   - 通过 M: 首次读取一个新上传的文件：产生 2 次 GET，均 `cache=MISS`；
     第二次通过 F: 读取同一文件：2 次 GET 均 `cache=HIT`；两次文件 SHA-256 与源一致。
     （该文件包含 2 个对象块，因此每次读取出现 2 次 GET。）
3. **bucket 是缓存 key 的一部分**
   - 创建两个新 bucket，写入同一个对象 key、不同内容：
     - bucket A：`shared/cache-namespace-test.txt` = `volume-A-content`
     - bucket B：`shared/cache-namespace-test.txt` = `volume-B-content`
   - 经 nginx 读取：A 首次 `MISS`、二次 `HIT` 返回 A 内容；B 首次 `MISS`、二次 `HIT`
     返回 B 内容，未发生 A/B 串缓存。
4. **本地缓存与中央缓存分层**
   - 两个客户端使用不同本地 `cache.root`、重新挂载后，M: 的第一次读取回源（MISS），
     F: 的第一次读取直接命中中央缓存（HIT）；说明客户端本地缓存和中央缓存是独立层。
5. **access key 命名空间**
   - nginx 日志显示 `s3key=rustfsadmin`，配置的 cache key 含 `$brewfs_s3_access_key`；
     本次环境只有一组可用 S3 凭据，因此未做双 access key 轮换的端到端实测；
     按 bucket 的命名空间隔离已实测通过。

> 结论：本次测试使用了“新 bucket + 独立本地 cache.root”的失效策略，上传后的读校验和数据哈希
> 全部正确；不同 bucket 之间不会共享读缓存。卷重建时需要继续保持新 bucket / 新 access key /
> 手动 purge + 清本地缓存之一，不能在复用旧 bucket/key 的情况下直接重建卷。

## 8. 后续建议

- 若要提升并发上传吞吐：优先分析 RustFS 的对象小写/同步 I/O 路径（WSL ext4 VHDX 当前小同步写约
  1,000 IOPS）；可测试更高性能本地盘、native Linux 部署、RustFS 的 durability/fsync 配置和
  大文件对照。
- 测试 Windows 客户端绕过 nginx 直连 RustFS、以及大文件/混合读写场景，以进一步量化 nginx 与
  WinFsp 客户端的边界成本。
- 扩展 N=12/16 的测试，确定单用户 SLA 更低时的用户数上限。
- 为 flat 卷增加“卷代次/随机 slice 分区”机制（类似 workspace 的 `shared_bucket`），使卷重建
  在复用 bucket/access key 时也能自动产生不冲突的 object key；当前仍依赖新 bucket/access key 轮换。
- 为 metadata 缓存增加事件式失效（或按部署规模进一步缩短 TTL），以满足更强的一致读需求。
- 跨平台（Windows + Linux 同时挂载同一卷）并发读写一致性测试。
