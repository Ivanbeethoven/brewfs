# Windows WinFsp 多客户端并发测试（2026-12-15）

[WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp)

## 1. 环境

- 服务端（WSL Linux）：Redis 8.0.5（16379）、RustFS 1.0.7（9000，源码构建）、
  nginx proxy_cache（9002，中央 S3 读缓存，开启 HEAD 直通与 Range 转发）。
- 客户端：Windows 管理员会话，4 个独立 `brewfs-winfsp.exe` 进程，分别挂载不同盘符、使用独立
  `cache.root`。内核缓存默认模式 full：`FileInfoTimeout=5s`、`DirInfoTimeout=0`、
  `VolumeInfoTimeout=10s`、`SecurityTimeout=10s`。
- 测试卷：bucket `brewfs-shared`，Redis DB6；`/shared` 为 root:root 0777，用于跨用户共享。
- 角色（users.yaml）：
  - alice editor（read/write/create/rename），Y:
  - bob viewer（read），X:
  - carol maintainer（全部 5 项能力），W:
  - dave maintainer（全部 5 项能力），V:

## 2. 并发写（3 个客户端，完整数据集）

数据源：17,683 文件 / 1,876,687,108 字节（1,789.7 MB）。
按文件大小贪心分配到三个客户端（NTFS 硬链接分片，不额外占空间），每个客户端写入自己的
`/shared/concurrent2-*` 目录：

| 客户端/角色 | 文件数 | 字节数 | 完成时间 |
|---|---|---|---|
| alice / editor | 5,893 | 625,562,363 | 30.01 s |
| carol / maintainer | 5,894 | 625,562,489 | 30.64 s |
| dave / maintainer | 5,896 | 625,562,256 | 30.21 s |
| **合计** | **17,683** | **1,876,687,108** | **wall 30.64 s** |

- 聚合吞吐 **58.4 MB/s**，**577 files/s**；robocopy 退出码 1（已成功复制文件）。
- 正确性：对源分片与目标树分别计算“排序后的相对路径 + 每个文件 SHA-256”的总哈希，三个客户端
  全部一致；文件数 / 字节数一致。
- 对比单客户端 WinFsp + RustFS/nginx 完整数据集复制：最终二进制复跑 67.28 s、26.6 MB/s、
  263 files/s（源页缓存较暖）；更早一轮 89.91 s、19.9 MB/s、197 files/s（源页缓存较冷）。
  三客户端并发写时源分片也处于较暖页缓存状态；相对 67.28 s 的单客户端，wall 约为 1/2.20、
  聚合吞吐约 2.20×。两轮单客户端结果差异较大，说明源页缓存和网络/S3 预热影响明显，因此该
  加速比只作为同环境下的参考，不是严格受控的冷缓存对比。

## 3. 并发读（4 个客户端，同一目录）

清空 nginx 中央缓存，并让四个客户端用全新本地缓存重新挂载；四个客户端同时读取同一目录
`/shared/concurrent2-carol`（5,894 文件 / 625,562,489 字节）。每个客户端读取所有文件并计算
逐文件 SHA-256 树哈希（读操作本身在计时内）：

| 客户端 | 完成时间 | 树哈希 |
|---|---|---|
| alice | 33.28 s | 与源一致 |
| bob | 33.48 s | 与源一致 |
| carol | 33.61 s | 与源一致 |
| dave | 33.42 s | 与源一致 |
| **aggregate** | **wall 33.61 s** | 4/4 一致 |

- 聚合吞吐 **71.0 MB/s**，**701 files/s**（4 × 625.6 MB / 33.61 s）。
- nginx 中央缓存在此期间共处理 **47,152 次 GET**：**35,364 HIT (75.0%)**、
  **11,788 MISS (25.0%)**。这是从空中央缓存开始、4 个客户端并发访问同一批对象的结果；
  说明跨客户端共享读缓存生效（每个对象首次读回源，后续并发读取命中）。
- 本地缓存互相独立：每个客户端挂载前都删除各自的 `cache.root`，因此不是读取本地 L2。

## 4. RBAC 与 POSIX 并发组合

同一批挂载同时完成角色矩阵验证（详见 `winfsp-auth.md` / `multitenancy.md`）：

- viewer(bob)：读取 public/team 成功，读写私有文件被 POSIX 拒绝；创建、写、改名、删除、创建目录
  全部被角色层拒绝。
- editor(alice)：创建、写、改名成功；删除被编辑器角色（无 DELETE）拒绝。
- maintainer(carol/dave)：全部操作成功。
- 未授权用户 mallory 和错误 token 的 alice 在挂载前失败。

上述并发写入只有 editor/maintainer 参与（viewer 没有写权限，未参与并发写；参与并发读）。

## 5. 复测中发现并修复的问题

首次并发写时三个 robocopy 都在大量文件上出现 `ERROR 5 Changing File Attributes`，并发测试停滞。
定位结果：

1. robocopy 把目标文件属性设为只读（POSIX 0444）后，需要再次打开句柄修改属性；
2. 此时 Windows 以 `FILE_WRITE_ATTRIBUTES`（仅属性写）打开文件，适配器的
   `requested_access` 把该权限也当成 POSIX 数据写权限，于是 VFS 因文件 mode 0444 拒绝打开，
   robocopy 报 Access denied；三个用户（包括 maintainer）都受影响。
3. 修复：`requested_access` 只把 `FILE_READ_DATA/FILE_READ_EA/...` 与
   `FILE_WRITE_DATA/FILE_APPEND_DATA/FILE_WRITE_EA/...` 映射为 POSIX 数据读写；仅有属性访问权限时
   以只读句柄打开，让 `set_basic_info` 通过 VFS `set_attr` 的 owner 检查完成属性修改。
   RBAC 的 WRITE 能力检查仍保留在 `set_basic_info` 中。

修复后重跑：小型 robocopy 五个文件全部成功且不再只读；完整三客户端并发写 30.64 s 完成并逐字节
一致；RBAC 矩阵结果不变。

## 6. 说明与限制

- 并发写是“共享同一卷/同一 Redis/同一 RustFS，但每个客户端写自己的目标子树”，用于测量多客户端
  并行吞吐，不涉及同路径写冲突；未做同名文件并发覆盖的冲突语义测试。
- 并发读是对同一目录的并发只读访问，已验证中央缓存共享与逐字节正确性。
- 读写计时中包含了逐文件 SHA-256 计算，会抬高部分 CPU 开销；但四个客户端使用完全相同的
  读取/校验方式，结果可横向比较。
- 中央缓存键含 Range 与 access key；当前 RustFS 读路径按 Range 请求，存在 Range 变体缓存碎片化，
  后续可改为整对象缓存。
- 目录内核缓存 `DirInfoTimeout` 仍保持 0（非零会触发大目录截断，另见 `central-cache.md`）。
- 多用户并发上传扩展（N=1/2/4/8）、瓶颈分析和缓存失效验证见 `winfsp-upload-scaling.md`。
- 本页的 58.4 MB/s（3 客户端并发写）与 71.0 MB/s（4 客户端并发读）是特定并发数与工作负载下
  的聚合值，不是单客户端或服务端固定上限。单客户端 1 GiB 远端 PUT 窗口实测 2.059 s
  （≈521.5 MB/s），8 客户端 × 1 GiB 的 durable 聚合约 95.2 MB/s；详见
  `winfsp-upload-scaling.md` 第 9、11 节。上传监控/异步取消与常驻服务分别见
  `winfsp-upload-monitor.md`、`winfsp-service.md`。
