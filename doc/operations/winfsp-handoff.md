# BrewFS Windows WinFsp 工作交接文档

日期：2026-12-15  
仓库：`https://github.com/Ivanbeethoven/brewfs`  
分支：`feature/winfsp`（不要合并到 `main`，除非需求方明确要求）  
PR：[Ivanbeethoven/brewfs#46](https://github.com/Ivanbeethoven/brewfs/pull/46)（当前状态以 GitHub 为准，尚未合并）  
代码状态：已完成 G1–G4（上传监控/异步取消/常驻服务/文档修正）与 G5 复现压测；代码提交 `46baea7`、文档提交 `fe87e43`（含本次状态回填，见 `git log --oneline -5`）；已推送 `feature/winfsp`，PR #46 已更新（未合并 `main`）。
CI 状态：本轮最终门禁通过（fmt / diff-check / cargo check / build / test / fuse runtime checks / clippy，compose shell 检查；见第 6 节）。

---

## 1. 目标与背景

目标：为 BrewFS 增加 Windows 原生客户端（WinFsp），让 Windows 机器直接挂载由 Linux 侧提供的 BrewFS 卷；并验证：

- S3 后端对接真实 RustFS；
- nginx 中央 S3 读缓存（多客户端共享的 L2 缓存）；
- 多用户身份 + RBAC 角色；
- WinFsp 内核文件属性缓存；
- 多客户端并发读写；
- 所有改动保留在 `feature/winfsp`，不合并 `main`。

当前架构中没有中央 BrewFS 服务端进程。Windows 客户端 `brewfs-winfsp.exe` 直接连接：

```
Windows 客户端（可多个进程 × 多用户，各自独立 cache.root）
        │  S3 协议 + Redis 协议
        ▼
nginx proxy_cache（中央 S3 L2 读缓存，测试端口 9002）
        │
        ▼
RustFS 1.0.7（对象存储，测试端口 9000）
Redis（中央元数据，测试端口 16379）
```

- Windows 客户端：每个用户一个 `brewfs-winfsp.exe` 进程，身份由 users.yaml 映射。
- 本地缓存：每个客户端一个独立 `cache.root`（L1，WinFsp 进程内）。
- 中央缓存：nginx proxy_cache（L2，只读缓存，写请求透传）。
- Linux 侧已有 FUSE 客户端，与 Windows 客户端共享 Redis 元数据和 RustFS 对象存储。

---

## 2. 完成内容与代码位置

### 2.1 WinFsp 适配器

- `src/winfsp/mod.rs`
  - WinFsp `FileSystemContext` 实现：open/create/read/write/read_directory/rename/delete/set_basic_info 等。
  - 权限检查：POSIX 权限（由 VFS 强制执行）+ RBAC 能力层（WinFsp 回调层）。
  - 内核缓存参数：通过当前 `FSP_FSCTL_VOLUME_PARAMS` 布局设置 `Version` 和超时有效位。
  - 大目录枚举：`read_directory` 根据目录大小预分配 DirBuffer；溢出时加倍重试。
  - `ensure_mount_point`：目录挂载点必须不存在，由 WinFsp 创建；已存在会返回对象已存在错误。
  - `requested_access`：只把数据/EA 访问映射为 POSIX 读写；属性访问不再要求 POSIX 数据写权限（见第 5 节修复）。
- `src/winfsp/setup.rs`
  - 读取 users.yaml 的 `users` 和 `roles`，解析角色权限。
  - `resolve_identity`：Windows 用户 → POSIX uid/gid/groups/capability；未知用户或错误 token 在挂载前失败。
  - TTL 默认值：元数据 TTL 5000 ms、open-file cache 30000 ms、缓存容量 65536。
- `src/winfsp/permission.rs`
  - 能力位：READ=1，WRITE=2，CREATE=4，DELETE=8，RENAME=16，ALL=31。
- `src/bin/brewfs-winfsp.rs`
  - Windows 挂载 CLI：`brewfs-winfsp mount <drive-or-dir> ...`。
  - 2026-12-15 新增 `status [--watch] [--json]` 与 `cancel --ino/--path` 子命令（上传监控/取消，
    见 `winfsp-upload-monitor.md`）；`service` 常驻服务与 `deploy/winfsp/register-service.ps1` /
    `unregister-service.ps1` 已落地并实测（类名 `brewfs`，Startup 自启，当前实例 PID 28152），
    见 `winfsp-service.md`。
- `build.rs` / `Cargo.toml`
  - `winfsp` feature（依赖 `winfsp` 0.13.2、`winfsp-sys` 0.12.1）。
  - Windows 链接使用 `/DELAYLOAD:winfsp-x64.dll`。
  - 构建命令：
    ```powershell
    cargo build --release -p brewfs --bin brewfs-winfsp --no-default-features --features winfsp
    ```

### 2.2 中央 S3 缓存

- `deploy/s3-cache/nginx.conf`
  - GET 读缓存；PUT/HEAD 不缓存。
  - 缓存 key：`method + URI + Range + S3 access key id`。
  - **HEAD 直通**：nginx proxy_cache 会把 HEAD 改成 GET，破坏 SigV4。
  - **显式转发 Range**：nginx 在 Range MISS 回源时会丢失 Range，RustFS 报
    `missing signed header: range`。
  - access key 从 `Authorization` 提取，用于按卷/凭据隔离缓存。
- `deploy/s3-cache/purge.sh`：停 nginx → 清缓存目录 → 重启。
- `deploy/s3-cache/README.md`：部署、验证、缓存失效方法。
- 缓存失效策略：
  1. 推荐：卷重建时轮换 S3 access key（cache key 自动隔离）；
  2. bucket 名不复用；
  3. 手动 `purge.sh`；
  4. 客户端 `cache.root` 必须按卷隔离，中央缓存无法清客户端本地缓存。

### 2.3 多租户身份与 RBAC

- `deploy/winfsp/users.yaml.example`：users + roles 示例。
- users.yaml 关键字段：
  - `users.<name>.uid/gid/groups/token/role`
  - `roles.<name>.permissions`
- 角色语义：viewer（read）、editor（read+write+create+rename）、maintainer（再加 delete）、admin。
- 环境变量：
  - `BREWFS_WINFSP_USERS_FILE`：users.yaml 路径；
  - `BREWFS_WINFSP_USER`：用户；
  - `BREWFS_WINFSP_TOKEN`：token。
- 不设置 users 文件时使用 legacy root 身份（uid=0，全权限），仅用于兼容旧挂载/测试。
- 重要：RBAC 能力不能绕过 BrewFS 的 POSIX mode/owner 检查；两层同时生效。

### 2.4 WinFsp 内核缓存

当前默认（环境变量未显式覆盖）：

| 参数 | 默认 | 状态 |
|---|---:|---|
| `FileInfoTimeout` | 5000 ms | 已启用并验证 |
| `VolumeInfoTimeout` | 10000 ms | 已启用 |
| `SecurityTimeout` | 10000 ms | 已启用 |
| `DirInfoTimeout` | 0 ms | **保持关闭**（非零会导致大目录截断） |

环境变量：

- `BREWFS_WINFSP_VPARAMS=off|version|full`（默认 full；full 会设置当前版本结构和有效位）
- `BREWFS_WINFSP_FILE_INFO_TIMEOUT_MS`
- `BREWFS_WINFSP_DIR_INFO_TIMEOUT_MS`
- `BREWFS_WINFSP_VOLUME_INFO_TIMEOUT_MS`
- `BREWFS_WINFSP_SECURITY_TIMEOUT_MS`
- `BREWFS_META_CACHE_TTL_MS`、`BREWFS_OPEN_FILE_CACHE_TTL_MS`

**注意**：`DirInfoTimeout ≠ 0` 在当前 WinFsp/Rust 适配器组合下仍然会让大目录只返回前 385 条（QY70 目录 3,168 条只看到 385 条，整个数据集只看到 9,465 条）。不要默认开启；详见第 7 节。

### 2.5 文档清单

均位于 `doc/operations/`：

- `winfsp.md`：WinFsp 功能、性能、限制、架构。
- `winfsp-auth.md`：身份映射、POSIX 权限、RBAC 端到端测试。
- `multitenancy.md`：多租户模型、凭据、角色、隔离边界。
- `central-cache.md`：中央 S3 缓存设计、SigV4 注意点、RustFS 实测、缓存失效。
- `winfsp-concurrency.md`：Windows 多客户端并发测试细节与结果。
- `winfsp-upload-scaling.md`：多用户上传扩展（N=1/2/4/8）、性能瓶颈与缓存失效验证。
- `winfsp-upload-monitor.md`：上传监控（每文件快照、控制通道、`status`）、异步取消语义与验收（2026-12-15 新增；实现细节以最终代码为准）。
- `winfsp-service.md`：常驻服务（`service` 子命令、Launcher 注册、自启、崩溃恢复与残留挂载点清理；2026-12-15 新增；实现细节以最终代码为准）。
- `winfsp-handoff.md`：本文档。

---

## 3. 当前测试环境与状态

### 3.1 当前测试服务（WSL Ubuntu-26.04）

截至交接时仍在运行：

| 服务 | 端口 | 备注 |
|---|---:|---|
| Redis 8.0.5 | 16379 | 测试实例，监听 0.0.0.0 |
| RustFS 1.0.7 | 9000 | 从源码构建的 release 二进制 |
| nginx | 9002 | 中央 proxy_cache |

- RustFS 二进制：`/var/tmp/rustfs-src/target/release/rustfs`
- RustFS 数据目录：`/var/tmp/rustfs-data`
- RustFS 默认测试凭据：`rustfsadmin` / `rustfsadmin`（**仅测试，生产必须更换**）
- nginx 测试配置：`/var/tmp/s3-cache/nginx.conf`
- nginx 缓存目录：`/var/tmp/s3-cache/data`（测试后约 738 MB）
- nginx access log：`/var/tmp/s3-cache/access.log`
- 测试 bucket / Redis DB：
  - `brewfs-data` + Redis DB5：完整 17,683 文件数据集和两次全量复制目标
  - `brewfs-shared` + Redis DB6：RBAC、认证、并发读写测试数据
  - `brewfs-scale-20261215` + Redis DB7：8 用户并发上传扩展测试卷（独立新缓存 namespace）
  - `brewfs-manual-20261215-1322` + Redis DB8：当前常驻服务卷（挂载 `C:\Users\Lenovo\Desktop\BrewFS-Test`；P0/P1/service 测试数据）
- 测试服务脚本（未提交到仓库）位于：
  `C:\Users\Lenovo\Documents\deepseek-harness\default-workspace\`
  - `winfsp-redis.sh`
  - `rustfs-cache-start.sh`
  - `clear-central-cache.sh`
  - `setup-shared-volume.sh`
  - `setup-scale-volume.sh`
  - `inspect-shared-volume.sh`
  - `start-user-mount.ps1`
  - `rbac-windows-test.ps1`
  - `concurrent-write-test.ps1`
  - `concurrent-read-test.ps1`
  - `prepare-concurrent-sources.ps1`
  - `prepare-scale-sources.ps1`
  - `prepare-big-source.ps1`
  - `prepare-big4-source.ps1`
  - `prepare-1g-source.ps1`
  - `scale-run.ps1`
  - `scale-winmon.ps1`
  - `scale_monitor.py`
  - `scale_nginx_stats.sh`
  - `wait-nginx-quiet.sh`
  - `print-log-range.sh`
  - `cache-namespace-test.py`
  - `net_sink.py`
  - `read-tree.ps1`
  - `run-brewfs-ci.sh`
  - `run-extra-ci.sh`

> 这些测试脚本是交接时的工作区辅助文件，尚未提交到 Git 仓库；如果后续要继续用它们，建议整理后放入仓库（例如 `tools/winfsp-test/`）。本轮 G5 复现脚本/报告（`g5-repro.ps1`、`g5-audit.sh`、`g5-repro-report.md`）与 `_scratch/service-test.txt`、`_scratch/p1run-*` 等也在工作区，尚未入库。

### 3.2 Windows 侧

- 测试客户端二进制：`C:\Users\Lenovo\Documents\deepseek-harness\default-workspace\brewfs-win\target\release\brewfs-winfsp.exe`
- Windows 源码副本（非 Git）：`C:\Users\Lenovo\Documents\deepseek-harness\default-workspace\brewfs-win`
- 真正的 Git 仓库：WSL `/home/lenovo/src/brewfs`（`feature/winfsp` 分支）。
- 数据集：`D:\qy-unpacked\qy-steel-full-delivery-20261127`（17,683 文件 / 1,789.7 MB）。
- 测试 users 文件：`D:\winfsp-users.yaml`（alice/editor、bob/viewer、carol/maintainer、dave/maintainer；另含并发扩展测试用户 scale1..scale8/editor；**测试 token 是明文**）。
- 测试缓存/配置/日志：
  - `D:\winfsp-users.yaml`、`D:\winfsp-user-cache\`、`D:\winfsp-user-logs\`
  - 并发测试分片源：`D:\winfsp-concurrent-src\client1..3`
  - 并发测试结果：`D:\concurrent-read-result.txt`、`D:\hash-*.txt`
  - 8 用户上传测试源：`D:\winfsp-scale-src\client1..8`；源哈希 `D:\scale-hash-src1..8.txt`
  - 上传测试结果：`D:\winfsp-scale-results\scale-*.json`、`wslmon-*.csv`、`winmon-*.csv`、`robocopy-*.log`
- 当前状态（2026-12-15 晚）：已注册并运行常驻服务 `brewfs\default`（PID **28152**，Session 0），
  挂载 `C:\Users\Lenovo\Desktop\BrewFS-Test`（卷 `brewfs-manual-20261215-1322`/DB8）；Startup 条目
  `BrewFS WinFsp.cmd` 已就位；旧测试盘符已释放；测试数据保留在 RustFS/Redis 中。注册/Startup/
  日志/切换卷见 `winfsp-service.md`。

### 3.3 构建环境（Windows）

从原来的测试环境记录：

- PATH 需要包含 `C:\Users\Lenovo\.cargo\bin` 和 `tools\protoc\bin`。
- `PROTOC=C:\Users\Lenovo\Documents\deepseek-harness\default-workspace\tools\protoc\bin\protoc.exe`
- `LIBCLANG_PATH=C:\Users\Lenovo\Documents\deepseek-harness\default-workspace\tools\libclang\clang\native`
- WinFsp 2.1 运行时已安装；`winfsp-x64.dll` 需要放在 exe 同目录。
- 构建命令：
  ```powershell
  cargo build --release -p brewfs --bin brewfs-winfsp --no-default-features --features winfsp
  ```

---

## 4. 快速使用

### 4.1 单用户/legacy root 挂载

必须以管理员权限运行（驱动/盘符挂载需要高完整性令牌）：

```powershell
$env:AWS_ACCESS_KEY_ID = 'rustfsadmin'
$env:AWS_SECRET_ACCESS_KEY = 'rustfsadmin'
$env:AWS_REGION = 'us-east-1'
$env:AWS_EC2_METADATA_DISABLED = 'true'

brewfs-winfsp.exe mount Z: `
  --config D:\winfsp-config.yaml `
  --data-backend s3 --s3-bucket brewfs-data `
  --s3-endpoint http://172.30.252.28:9002 `
  --s3-region us-east-1 --s3-force-path-style true `
  --s3-disable-payload-checksum true `
  --meta-backend redis --meta-url redis://172.30.252.28:16379/5
```

```yaml
# D:\winfsp-config.yaml
cache:
  root: D:\winfsp-cache
```

### 4.2 多用户/RBAC 挂载

每个用户一个独立进程、独立盘符、独立缓存：

```powershell
$env:BREWFS_WINFSP_USERS_FILE = 'D:\winfsp-users.yaml'
$env:BREWFS_WINFSP_USER = 'alice'
$env:BREWFS_WINFSP_TOKEN = 'alice-token'

brewfs-winfsp.exe mount Y: ...
```

- 同一 users.yaml 不要多个 Windows 用户共享同一个导入/挂载进程；身份是进程级的。
- 需要重新加载 users.yaml 时，停止并重启对应进程。

### 4.3 挂载点注意

- 盘符（`Z:`）必须在管理员会话中使用。
- **目录挂载点必须不存在**：当前 WinFsp 版本会自己创建目录；预创建目录会导致对象名已存在错误。
- 卷参数 `case_sensitive_search(true)` 已设置，避免 WinFsp 默认大写规范化破坏 BrewFS 重命名。
- 内核缓存开关/超时通过第 2.4 节环境变量调整。

---

## 5. 测试结果摘要

### 5.1 性能基线

数据集：17,683 文件 / 1,789.7 MB（1,876,687,108 字节）。

| 路径 | 耗时 | 吞吐 | 文件速率 |
|---|---:|---:|---:|
| Linux FUSE `cp -r` | 37.1 s | 49.6 MB/s | 476 files/s |
| Windows WinFsp，local-fs（长元数据 TTL） | 62.2 s | 28.8 MB/s | 284 files/s |
| Windows WinFsp + RustFS/nginx，最终二进制 | 67.3 s | 26.6 MB/s | 263 files/s |
| Windows WinFsp + RustFS/nginx，较早一轮 | 89.9 s | 19.9 MB/s | 197 files/s |
| Windows rclone mount（WebDAV） | 181.2 s | 9.9 MB/s | 98 files/s |
| Windows rclone copy（WebDAV 直传） | 732.7 s | 2.4 MB/s | 24 files/s |

说明：两轮 WinFsp+RustFS 结果差异明显，和源文件页缓存/网络预热有关；引用性能时需注明条件。

### 5.2 并发测试

**3 个客户端并发写**（alice/editor、carol/maintainer、dave/maintainer，完整数据集硬链接分片）：

- wall **30.64 s**，聚合 **58.4 MB/s**，**577 files/s**；
- alice 5,893 文件 / 625,562,363 字节，carol 5,894 文件 / 625,562,489 字节，dave 5,896 文件 / 625,562,256 字节；
- 三份目标数据的逐文件 SHA-256 树哈希与源分片全部一致。

**4 个客户端并发读**（alice/bob/carol/dave，同一个 5,894 文件 / 625,562,489 字节目录；客户端本地缓存全新、中央缓存清空）：

- wall **33.61 s**，聚合 **71.0 MB/s**，**701 files/s**；
- 四个客户端树哈希全部与源一致；
- nginx 47,152 次 GET：35,364 HIT（75.0%）/ 11,788 MISS（25.0%）。

### 5.3 RBAC / 认证

- viewer(bob)：读 public/team 成功；读写私有文件被 POSIX 拒绝；创建/写/改名/删除/创建目录均被角色拒绝。
- editor(alice)：创建/写/改名成功；删除被角色拒绝。
- maintainer(carol/dave)：全部操作成功。
- 未授权用户 mallory、错误 token 的 alice：在挂载前失败。
- 权限掩码：alice `0x17`、bob `0x1`、carol/dave `0x1f`。

### 5.4 内核缓存与大目录

- 默认 `mode=full`，`FileInfoTimeout=5000ms`、`DirInfoTimeout=0`、`VolumeInfoTimeout=10000ms`、`SecurityTimeout=10000ms`。
- 完整数据集 17,683 文件、QY70 大目录 3,168 条都能完整列出。
- `DirInfoTimeout=1000ms` 测试仍出现截断：QY70 385/3,168，总计 9,465/17,683；所以默认关闭。
- 根因尚未完全定位；初步判断与 WinFsp 内核目录缓存（64K 缓存）和用户态分页响应的交互有关，后续可考虑升级 WinFsp 或提供最小复现工程。

### 5.5 已发现并修复的问题

1. **nginx 把 HEAD 改成 GET 发往 RustFS** → SigV4 失败（`SignatureDoesNotMatch`）。  
   解决：HEAD 走 `@head_passthrough` 不缓存。
2. **nginx 在 Range 缓存 MISS 时丢失 Range 头** → RustFS `missing signed header: range`。  
   解决：`proxy_set_header Range $http_range`，并把 Range 放入缓存 key。
3. **WinFsp 仅属性打开被映射为 POSIX 数据写** → robocopy 在 0444 文件上改属性报 `ERROR 5 Changing File Attributes`。  
   解决：`requested_access` 只对数据/EA 权限映射 POSIX 读写，属性访问走只读句柄；`set_basic_info` 仍做角色 WRITE 和 VFS owner 检查。代码提交 `54abebd`。
4. **WinFsp 默认 Version=0 导致所有超时继承 FileInfoTimeout**：已通过当前 VolumeParams 布局 + 有效位显式设置，默认关闭 DirInfoTimeout。
5. **Windows 测试会话失去管理员令牌导致 WinFsp 挂载 `0xD0000022`**：已确认是环境问题；本轮管理员会话中已解决并重跑。

### 5.6 多用户并发上传扩展与缓存失效（2026-12-15 补充）

- 8 个独立用户（scale1..8，editor）分别挂载 F: 到 M:，把完整 17,683 文件数据集按字节切成 8 份，
  并发上传到同一个新卷的不同目录；N=1/2/4/8 全部成功，8 个目标子树逐文件 SHA-256 与源一致。
- 聚合吞吐：23.8（N=1）→ 42.9（N=2）→ 63.8–67.5（N=4）→ 63.9–64.1 MB/s（N=8）；
  单用户吞吐 N=4 约 16–18 MB/s，N=8 约 8 MB/s。约 4 个用户时达到聚合饱和。
- 瓶颈：host CPU 约 50%、WSL CPU 约 14.6%、nginx 约 0.17 核、Redis 约 0.28 核；原始
  Windows↔WSL TCP 约 1.25 GiB/s；RustFS 约 2.27 核。WSL 磁盘 busy-time 高（N=8 平均约 133%）、
  iowait 约 5.8%；4 KiB 同步写仅约 1,047 IOPS。主要瓶颈定位为**服务端 RustFS 的磁盘小写/同步 I/O
  路径**（小文件负载特征），不是 CPU、nginx、Redis 或网络。
- 缓存失效策略：本次测试卷使用全新 bucket `brewfs-scale-20261215`，每个客户端独立 `cache.root`；
  上传期间只有 PUT（N=8 共 17,683 次 PUT，GET=0），上传后新文件首次读取 MISS、换独立客户端再读
  HIT；两个 bucket 写入同一 key 不串缓存。卷重建使用新 bucket / 轮换 access key，客户端缓存根
  独立或清空，`purge.sh` 兜底；flat 卷切片 ID 在重建时可能从头开始，不能复用旧 bucket/access key
  且不清缓存。
- 大文件对照（8 个客户端各 1 GiB 随机文件，nginx 路径）：客户端可见 robocopy 仅 7.57 s，但
  远程 PUT 持续 86.04 s（1,709 个 PUT 在客户端返回后完成），**该 8 客户端争用 + 排空场景**的
  端到端持久聚合吞吐为 **95.2 MB/s**（≈95.2 MiB/s；源文件为刚生成的硬链接，处于页缓存热
  状态）。客户端可见的 1 GiB/s 级速度主要是写回缓冲，不能作为持久上传能力依据；95.2 MB/s
  不是单客户端或服务端固定上限。
- 单客户端复测（2026-12-15 补充，经 nginx 9002 → RustFS 1.0.7）：1 GiB 单文件远端 PUT 完成
  窗口 13:24:01.094→13:24:03.153（2.059 s，257 PUT / 514 对象 / 1,073,907,975 B，≈521.5 MB/s）；
  100 个小文件整批（`batch2`）客户端可见 0.523 s、远端窗口 0.343 s（100 PUT / 189 对象 /
  51,612,902 B，≈150.5 MB/s），哈希 100/100 一致；首次手动复制 99 个小文件窗口 0.642 s
  （≈80.3 MB/s；原计划 100 个，`small-001.bin` 未落地，属已记录的偶发复制丢文件现象）。
  **「服务端约 100 MB/s 上限」不成立**；完整条件与口径见 `winfsp-upload-scaling.md` 第 11 节。
- 直连 RustFS 对照（小文件 N=8，源页缓存已热）：26.78 s / 66.8 MB/s，与经 nginx 的
  27.92–28.01 s / 63.9–64.1 MB/s 基本一致。**上传路径不需要中央读缓存**；若多客户端共享冷数据
  读多，再保留 nginx 读缓存。直连可去掉缓存失效复杂度，但仍需按卷使用新 bucket/access key 和
  独立 `cache.root`。
- 详细方法、资源数据、原始诊断与后续建议见 `doc/operations/winfsp-upload-scaling.md`。

### 5.7 最终交付状态（G1–G5，2026-12-15 晚）

| 目标 | 最终状态 | 关键证据 |
|---|---|---|
| **G1 上传可观测** | ✅ 完成 | 每文件快照 + 命名管道控制面 + `status [--watch] [--json]`/`--json` NDJSON + `cancel`；p0run-2：客户端 0.429/1.578 s、远端窗口 2.478 s、`all_done_at_ms` 仅晚 **+33 ms**（≤1 s）；控制管道 233 竞态根因定位并修复（写完响应不 `disconnect()`），service 实例 `status --pid` 20/20；见 `winfsp-upload-monitor.md` 8.6–8.7。 |
| **G2 异步取消** | ✅ 完成（默认 `UploadBeforeCommit`；P2 待完善） | 两遍删除修复迟到 PUT：p1run-3 `slices_deleted=7 blocks_deleted=56 committed_chunks=16 coalesced_skipped=0 metadata_removed=true unlink=ok tasks_idle=true`；nginx DELETE 80（两遍各 40）、`put_slices_still_present=[]`、Redis/对象/暂存审计全清；幂等/已完成/不存在语义实测；重启不复活；p1run-1（delay 120ms）`slices_deleted=16 blocks_deleted=128`。**P2 `commit_before_upload` 跨客户端语义未做**。见 `winfsp-upload-monitor.md` 7、8.8。 |
| **G3 常驻服务** | ✅ 完成 | `service` + `register-service.ps1`/`unregister-service.ps1` + Startup 自启 + `Recovery=1`（崩溃 0.42 s 恢复）+ 残留 junction 清理 + `status`；service-test：100 文件 0.518 s/0 哈希不一致；非提权启停成功；当前注册实例 PID 28152 运行中。**Task Scheduler 启动 0xD0000022 限制**已记录并改用 Startup；service 子进程不支持盘符。见 `winfsp-service.md` 8。 |
| **G4 文档修正** | ✅ 完成 | 单客户端 1 GiB 远端 PUT 窗口 2.059 s（≈521.5 MB/s）；100 小文件 batch2 0.343 s（≈150.5 MB/s）；~95.2 MB/s 仅限 8 客户端争用+排空；历史数据保留；见 `winfsp-upload-scaling.md` 第 11 节、`winfsp.md` 5.3。 |
| **G5 偶发复制丢文件** | ⚠️ 未复现，保留待查 | 30 批 / 3,000 文件：0 缺失、0 哈希不一致、0 元数据/对象/PUT 异常；历史唯一缺失（13:40 `small-001.bin`）为 create 阶段未落库（无 inode/c-key/slice/PUT/对象）；无法排除批量级/Explorer/冷状态丢失；工作区 `g5-repro-report.md`。 |

**当前本机运行**：WinFsp 服务 `brewfs\default`（PID 28152，Session 0；挂载 `C:\Users\Lenovo\Desktop\BrewFS-Test`；卷 `brewfs-manual-20261215-1322`/DB8；Startup 条目 `BrewFS WinFsp.cmd`）——注册命令/状态见 `winfsp-service.md` 4.3、8.2。

**明确遗留（非本期完成）**：P2 `commit_before_upload` 跨客户端可见性/缓存语义；Task Scheduler `0xD0000022` 根因；多用户/多实例 service、盘符 service 模式；G5 批量级/Explorer/冷状态复现；G5 报告尚未入库（工作区）。

---

## 6. CI 与提交记录

最近一次完整 CI（当前代码状态，2026-12-15）全部通过：

```text
cargo fmt --all --check                    exit=0
git diff --check                           exit=0
cargo check --workspace                    exit=0
cargo build --workspace                    exit=0
cargo test --workspace --lib --bins        exit=0
cargo check brewfs fuse-tokio-runtime      exit=0
cargo check brewfs fuse-io-uring-runtime   exit=0
cargo clippy --workspace                   exit=0
```

另外按 `AGENTS.md` 执行了 compose 脚本语法/Shell 测试，全部 `rc=0`；当前 `rfuse3` 不是 workspace 成员，因此跳过 rfuse3 feature 检查。

> 本轮（监控/取消/服务化 + 文档）最终门禁：`run-brewfs-ci.sh` 全绿（fmt、diff-check、check、build、test --workspace --lib --bins、fuse-tokio-runtime、fuse-io-uring-runtime、clippy 均 exit=0；FAIL=0），`run-extra-ci.sh` compose shell 检查 rc=0。代码提交 `46baea7`、文档提交 `fe87e43`（含状态回填）；已推送 `feature/winfsp`，PR #46 已更新（未合并 `main`）。

本轮新增提交（其后为交接前提交）：

```
fe87e43 docs(winfsp): upload monitor/cancel/service runbooks and single-client throughput correction
46baea7 feat(winfsp): upload monitor, async cancel, and resident service mode
```

交接前关键提交：

```
fbfa0fc docs: clarify WinFsp+RustFS single-client benchmark variance
c646d81 docs: record Windows multi-client concurrency, RBAC, and kernel-cache results
54abebd winfsp: separate attribute-only opens from data write access
777152a central-cache: validate with RustFS and fix SigV4 HEAD/Range handling
3e41dda rustfmt: format previously unformatted code and new Windows adapter files
9f794c9 Add RBAC roles, WinFsp kernel FileInfo cache, and cache namespace/purge
5ec2d58 Fix WinFsp large-directory enumeration; revalidate full dataset
# 更早的功能提交：39add51, a05f6a2, 4f08fbc, ea1b5df
```

PR：`https://github.com/Ivanbeethoven/brewfs/pull/46`

---

## 7. 已知问题与后续建议

### 高优先级

1. **DirInfoTimeout 大目录截断**
   - 现象：`DirInfoTimeout≠0` 时 3,168 条大目录只返回 385 条；整个 17,683 数据集只返回 9,465 条。
   - 当前处理：默认 0，仅使用 FileInfo/VolumeInfo/Security 缓存。
   - 后续：升级 WinFsp 版本验证；构建最小 WinFsp FS 复现；或保持关闭并明确文档。
2. **并发覆盖/同路径冲突语义未测**
   - 当前并发写是各客户端写独立目标子树；未测同名文件并发覆盖、rename/delete 竞争。
   - 建议加并发元数据一致性/冲突测试。
3. **完整数据集并发读**
   - 并发读目前覆盖 5,894 文件 / 625.6 MB；尚未做 17,683 文件全量并发冷/暖读和 TTL 长短对照。
4. **Windows + Linux 同时挂载同一卷**
   - 多 Windows 客户端已验证；跨平台同时挂载的缓存一致性/锁行为未测。
5. **偶发复制丢文件（G5）**
   - 30 批 / 3,000 文件复测：0 缺失、0 哈希不一致、0 元数据/对象/PUT 异常；未复现。
   - 历史唯一一次缺失（13:40 手动复制 100 小文件只落地 99 个，`small-001.bin`）为 **create 阶段
     未落库**（无 inode/c-key/slice/PUT/对象分配），不是上传丢失。
   - 无法排除批量级/Explorer 手工/冷状态/长时间运行等条件；保留待查；工作区 `g5-repro-report.md`
     （未入库）记录了 30 批数据、复现脚本与后续方向。

**新增：常驻服务/控制面实测限制（2026-12-15 晚）**

- **Task Scheduler `0xD0000022`**：Task Scheduler 启动的进程（Limited、RunLevel Highest 管理员、
  甚至 SYSTEM；前台 `mount` 或 `launchctl start` 服务）挂载全部报 `STATUS_ACCESS_DENIED
  (0xD0000022)`；普通用户进程（`runas /trustlevel:0x20000`）与提权 shell 成功；whoami 各项一致，
  根因未定位。当前用 Startup 文件夹 + 普通用户 token 规避。
- **service 子进程不支持盘符**：session 0 下 `FspServiceContextCheck`/`DefineDosDevice` 失败
  （`0xD0000022`）；仅目录挂载点。
- **启动失败退避**：`with_start` 失败先 sleep 10 s 再返回错误；`Recovery=1` 约每 10 s 重试（修复前
  坏配置曾 1–2 s 重启、`service.err.log` 2,532 行）。
- **控制管道 233 已修复**：旧 `DisconnectNamedPipe` 丢弃未读响应；当前写完等客户端读/关（≤2 s），
  不再调用 disconnect；service `status --pid` 20/20。
- **P2 未做**：`commit_before_upload` 取消的跨客户端已读/缓存可见性仍待完善。

**新增：小文件并发上传瓶颈（2026-12-15 扩展测试）**

- 1/2/4/8 个 Windows 用户并发上传（完整数据集按 8 份切分到不同目录）全部成功；聚合吞吐约
  23.8 → 42.9 → 64–67 → 64 MB/s，约 4 个用户时饱和；N=8 时单用户约 8 MB/s。
- 主要瓶颈在服务端 RustFS 的小文件写入/磁盘 I/O 路径（磁盘 busy-time 高、iowait 升高；
  4 KiB 同步写约 1,047 IOPS）。CPU、nginx、Redis、网络均未饱和。
- 后续优化方向：RustFS 写入/fsync 配置、磁盘与部署方式、N>8 扩展；测试细节和
  缓存失效验证见 `winfsp-upload-scaling.md`。
- 大文件对照（8 × 1 GiB 随机文件）：客户端可见 robocopy 7.57 s；但远程 PUT 持续 86.04 s，
  **该 8 客户端争用 + 排空场景**的端到端持久聚合吞吐约 95.2 MB/s，1,709 个 PUT 在客户端返回后
  完成。**大文件客户端可见时间主要来自写回缓冲，不能当作持久上传指标**；需要
  fsync/FlushFileBuffers 或等待后台 drain 的语义。
- 结论修正（2026-12-15 单客户端复测）：单客户端 1 GiB 远端 PUT 窗口 2.059 s（≈521.5 MB/s），
  100 小文件 `batch2` 远端窗口 0.343 s（≈150.5 MB/s）；不存在「服务端约 100 MB/s 上限」，
  95.2 MB/s 仅适用于 8 客户端大文件争用 + 排空场景。详见 `winfsp-upload-scaling.md` 第 11 节。
- 直连 RustFS（不经 nginx）小文件 N=8 源热缓存：26.78 s / 66.8 MB/s，与经 nginx 基本一致。
  上传不需要中央读缓存，直连是可行简化；读多共享场景再保留 nginx 缓存。

### 中优先级

5. **Range 缓存碎片化**：当前缓存 key 含 Range；随机读会产生多个条目。建议缓存整对象 + 本地切片返回。
6. **客户端本地缓存失效**：卷重建时中央缓存可通过 access key/bucket/purge 隔离，但客户端 `cache.root` 需要按卷隔离并手动清；可考虑后续自动清理/卷代次。
7. **Windows RBAC/身份易用性**：token 明文；可改为哈希/短时凭证；增加身份文件校验、审计日志。
8. **WinFsp 自动化测试**：当前测试脚本在工作区，建议整理进仓库并加自动化 Windows 作业（管理员环境）。
9. **S3 缓存高可用**：当前单 nginx 单点；生产建议多节点按 key 分片或客户端直连 fallback。

### 低优先级 / 后续功能

10. Windows 服务化（开机/登录按用户挂载）。
11. Windows ACL/SID 与 POSIX mode 双向映射。
12. Windows 客户端控制平面（`brewfs gc/info` 等）和指标暴露。
13. 缓存层统一签名或改用 S3 走 HTTPS 时的部署细节。

> 说明：第 10 项（Windows 常驻服务）与第 12 项中的上传监控/本地上传控制通道**已完成**
> （G1–G3），见 `winfsp-upload-monitor.md`（监控、控制通道 233 修复、P1 取消、P2 待完善）与
> `winfsp-service.md`（`service`、Startup 自启、Recovery、残留清理、Task Scheduler 限制、当前
> 注册实例 PID 28152）；本节其余内容保留交接时状态。

---

## 8. 交接操作清单

接手后建议按顺序：

1. 阅读 PR #46 和 `doc/operations/` 下的相关文档。
2. 在管理员 Windows 终端确认：
   - WSL 服务是否还在运行（9000 RustFS、9002 nginx、16379 Redis）；
   - 若无，运行工作区中的 `winfsp-redis.sh`、`rustfs-cache-start.sh`（注意这两个脚本会重置测试数据，运行前确认目标）。
3. 确认 Git 状态与最新提交（当前工作树可能含本轮未提交改动；以 lead 提交为准）：
   ```bash
   cd ~/src/brewfs
   git status
   git log --oneline -5
   ```
4. 如需重新构建 Windows 客户端，设置第 3.3 节构建环境后执行构建命令；**当前有已注册的常驻服务
   `brewfs\default`（PID 28152）占用 exe**：重建/替换 exe 前先 `launchctl stop brewfs default`
   （或 `unregister-service.ps1`），避免文件占用或旧进程继续运行。
5. 重新测试建议使用独立 bucket / Redis DB 和独立 `cache.root`，避免历史缓存污染：
   - 当前测试卷为 `brewfs-data`（DB5）、`brewfs-shared`（DB6）、`brewfs-scale-20261215`（DB7），
     以及当前常驻服务卷 `brewfs-manual-20261215-1322`（DB8）；
   - 测试前可清空 nginx 缓存（`clear-central-cache.sh`），并清空每个客户端的 `cache.root`。
   - 卷重建/复用 bucket 时遵守 `winfsp-upload-scaling.md` 第 7 节；不要在同一 bucket/access key 上
     直接重建 flat 卷而不清缓存。
6. 不要直接修改/重启 RustFS 测试服务后仍使用旧 Redis DB/bucket 的缓存而不清缓存；这会导致读旧数据（已发现并记录在 `central-cache.md`）。
7. 任何新提交继续在 `feature/winfsp` 上，先跑 CI（`run-brewfs-ci.sh` + `run-extra-ci.sh`），再推送并更新 PR。
8. 如需合并，由需求方决定；当前 PR 处于打开状态，尚未合并 `main`。
9. 上传监控/异步取消与常驻服务：见 `winfsp-upload-monitor.md` 与 `winfsp-service.md`；当前注册/
   Startup 自启/切换卷/`Task Scheduler` 限制见 `winfsp-service.md` 4.3、5.3、6、8。
10. 常驻服务重新登录自启验收：注销/重新登录，确认 Startup `BrewFS WinFsp.cmd` 触发
    `launchctl start brewfs default` 并挂载；切换卷用 `unregister-service.ps1` → `register-service.ps1`。

### 测试服务清理（如需）

当前服务的启动脚本位于工作区（见 3.1）。停止时请确认对应 PID/端口，避免影响其他项目；测试数据位于：
- RustFS：`/var/tmp/rustfs-data`
- nginx 缓存：`/var/tmp/s3-cache/data`
- Redis 测试实例：16379 端口
- Windows 测试缓存和日志：`D:\winfsp-*`

---

## 9. 交接联系信息 / 关键链接

- 仓库：`https://github.com/Ivanbeethoven/brewfs`
- PR：`https://github.com/Ivanbeethoven/brewfs/pull/46`
- 分支：`feature/winfsp`
- 代码入口：`src/winfsp/mod.rs`、`src/winfsp/setup.rs`、`src/winfsp/permission.rs`、`src/winfsp/service.rs`、`src/winfsp/monitor.rs`、`src/winfsp/control/`
- 部署配置：`deploy/s3-cache/`、`deploy/winfsp/`（`users.yaml.example`、`register-service.ps1`、`unregister-service.ps1`）
- 设计/测试文档：`doc/operations/winfsp*.md`、`doc/operations/central-cache.md`、`doc/operations/multitenancy.md`（含 `winfsp-upload-scaling.md`、`winfsp-upload-monitor.md`、`winfsp-service.md`）

如果后续需要继续推进，优先考虑：P2 `commit_before_upload` 跨客户端取消语义、Task Scheduler
`0xD0000022` 根因、多用户/多实例 service 与盘符 service 模式、G5 批量/Explorer/冷状态复现、
`DirInfoTimeout` 大目录截断、小文件并发上传 I/O 瓶颈与 17,683 文件并发读/冲突测试。服务化、
监控与取消已落地（见 `winfsp-service.md`、`winfsp-upload-monitor.md`）；生产部署前务必替换测试
凭据并增加缓存节点高可用。
