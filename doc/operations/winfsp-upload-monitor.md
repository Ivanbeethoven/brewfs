# BrewFS WinFsp 上传监控与异步取消（2026-12-15）

[WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp)

> 分支：`feature/winfsp`（不合入 main）
> 日期：2026-12-15
> 状态：**2026-12-15 最终版（按最终实现与实测更新）**。P0（快照、控制通道、`status`/`cancel` CLI）已实现并实测（8.6）；P1 取消（默认 `UploadBeforeCommit`）已实现并完成验收（含两遍删除、幂等、重启不复活；第 7 节、8.8）；P2 `commit_before_upload` 的跨客户端可见性/缓存语义仍待完善（8.3）。控制管道 233 竞态已定位并修复（3.3、8.7）。
> 关联：[winfsp.md](winfsp.md)、[winfsp-handoff.md](winfsp-handoff.md)、[winfsp-upload-scaling.md](winfsp-upload-scaling.md)、[winfsp-service.md](winfsp-service.md)。

## 1. 目标与范围

### 1.1 背景

WinFsp 写路径中，客户端 `write`/`close` 返回不等于远端对象已落盘：8 客户端 × 1 GiB 场景下，
客户端可见 robocopy 仅 **7.57 s**，远端 PUT 流到 **86.04 s** 才静默（1,709 个迟到 PUT；详见
[winfsp-upload-scaling.md](winfsp-upload-scaling.md) 第 9 节）。用户需要在桌面上得到类似
OneDrive / WPS 云盘的体验：

1. 复制文件时能看到**每个文件的上传进度/状态**；
2. 支持**异步取消**尚未完成（或已提交前缀）的上传，并清理未完成的数据与元数据；
3. 能识别「**远端真正完成**」的时刻，而不是只看客户端 `close` 返回。

本文对应 [winfsp-handoff.md](winfsp-handoff.md) 中的 G1（上传可观测）与 G2（异步取消）。
常驻服务形态见 [winfsp-service.md](winfsp-service.md)。

### 1.2 范围与边界

- **监控范围**：本挂载进程（本 `brewfs-winfsp.exe`；每个客户端独立进程与 `cache.root`）的
  上传。跨客户端/跨挂载聚合不在本期（P3）。
- **只读优先**：上传状态快照只读、不改变上传时序、不引入新的锁竞争；只有取消请求才改变状态。
- **控制面**：Windows 上使用独立的本地控制通道（命名管道，见第 3 节）；不改动 Linux FUSE 的
  Unix socket 控制平面。
- **写回语义**：默认仍为 `WriteBackMode::UploadBeforeCommit`；`CommitBeforeUpload` 下的取消
  语义与跨客户端可见性见第 7 节（P2 待完善）。
- **UI**：CLI 是首个可用形态；本地 Web 页面（SSE）与托盘属于 P3，以最终代码为准。

### 1.3 分期（对应 handoff A4）

| 阶段 | 内容 | 状态/说明 |
|---|---|---|
| **P0** | 每文件上传快照 + Windows 控制通道 + `status [--watch] [--json]` | **已实现并实测**（8.6）；控制通道 233 竞态已修复（8.7）；只读、零行为变更 |
| **P1** | 取消（默认 `UploadBeforeCommit` 未提交场景）：中止上传 + 清暂存 + 删元数据 + 删命名空间 | **已实现并完成验收**（含两遍删除）；语义见第 7 节、验收见 8.2/8.8 |
| **P2** | 取消（已提交前缀 / `commit_before_upload`）：删对象 + 删元数据 + 合并对象安全 + 跨客户端语义 | 合并对象按「跳过 + GC」处理；`commit_before_upload` 的跨客户端可见性/缓存语义**待完善**；见 7.1、8.3 |
| **P3** | Web UI/SSE、托盘、多挂载聚合 | 可选；不阻塞 P0–P2 |

> 当前工作树：P0、P1 已落地并完成实测；控制管道 233 竞态与 P1 迟到 PUT 竞态均已修复；
> `status`/`cancel`、命名管道控制面、实例发现、每文件快照/采样/历史、取消清理、`service`/注册
> 脚本均已可用。P2 的跨客户端语义仍待完善；服务模式见 [winfsp-service.md](winfsp-service.md)。

## 2. 「完成」的层次与数据来源

上传不是单一时刻。文档、日志和 UI 必须区分以下层次（尤其验收时）：

| 层次 | 含义 | 主要字段/来源 |
|---|---|---|
| **客户端可见完成** | 复制工具/write/close 返回 | robocopy / `Copy-Item` 时间；大文件可能远早于远端 |
| **本地暂存** | 写回数据已持久化到本地 `cache.root` 暂存 | `staged_bytes`、`writeback_persisted_bytes` |
| **远端上传完成** | 所有切片都已确认上传（无待传/在途数据） | `uploaded_bytes`、`pending_upload_bytes`、`inflight_bytes`；`upload_done_at_ms` |
| **元数据提交完成** | 切片元数据已提交到 Redis/元数据层，其他客户端可见 | `metadata_committed`、`committed_size`；`Done` |
| **全部完成（可观测）** | 当前无待处理/失败上传，记录最后一次完成时间 | `UploadsSummary.all_done_at_ms` |

**验收口径**：UI 显示的「全部完成」时刻应与 nginx/RustFS 侧实测远端窗口吻合（误差 ≤ 1 s）。
远端窗口由 `upload-burst-window.py` 从 nginx access log 的 PUT 时间与 RustFS 对象落盘 `mtime`
得出；必须等 PUT 流静默后再取，不能用客户端复制返回时间代替。详见
[winfsp-upload-scaling.md](winfsp-upload-scaling.md) 第 11 节。**P0 实测**（8.6）：`all_done_at_ms`
比远端最后对象 mtime 晚 **+33 ms**，满足 ≤1 s。

> 时间语义（当前实现，见 4.2/4.3）：
> - `upload_done_at_ms`：数据上传首次确认完成的时间；若之后又回到 `writing`/`uploading` 会清空重记。
> - `completed_at_ms`：文件首次被观测为 `done` 的时间。
> - `finished_at_ms`：文件首次进入任一终态（`done`/`failed`/`cancelled`）的时间。
> - `all_done_at_ms`：当 `pending == 0 && failed == 0` 时取最近一次 `done` 终态时间；若最近一次
>   终态是 `failed`/`cancelled` 则为空（`None`）。有活跃上传或尚未完成时也为空。
> - 采样间隔默认 100 ms（`BREWFS_WINFSP_UPLOAD_SAMPLE_MS` 可调，20–5000 ms）；monitor 同时在
>   writer 被回收/丢弃时通过 `UploadEventSink` 收到事件，避免两次采样之间完成的文件被漏记。
>   因此完成时间观测误差不超过一个采样间隔，叠加在远端对象落盘时间之后——验收按 ≤1 s 对齐。

### 2.1 上传失败时找回未提交数据

普通关闭最多等 250 毫秒让本次 Cleanup 的快照提交。超时后仍在上传的文件会保留在当前挂载进程中。
遇到对象存储故障时，先执行 `brewfs-winfsp status --mount Z: --json`，保存路径、inode、
失败记录和缓存目录。只要仍有在途写入，就保留挂载和源文件，恢复对象服务并等待正常重试。
确认活动任务和待上传字节已归零，检查失败记录，再从独立挂载核对文件大小和 SHA-256。
最终失败时，按下节从完整的恢复副本重建到新文件。不要先重启、取消或清空缓存。
重挂时，客户端检查当前卷的 `failed-uploads` 目录。发现 `.ubc` 或 `.partial` 会向标准错误输出警告。
这只表示发现旧副本，不能据此判断远程写入是否最终成功。请保留服务日志及副本，并按下节核对。
自动重试只在原写入器仍在运行时进行。重启后不会自动回写，因为原路径可能已经被覆盖、截断或删除。

普通 upload-before-commit（UBC）分块上传连续 5 次失败后，客户端先冻结当前切片并尝试将它
同步到本卷 `cache_root/failed-uploads/`，再分别等待 1、2、4 秒重试。单次请求超时另计。
WinFsp 默认开启扩展重试。只有原写入器仍持有该切片，且已经成功保存恢复副本，才会再等待
8 秒和 16 秒各试一次。重试沿用原对象键和切片的 180 秒总期限，取消会中断等待。
故障期间显式 Flush 可能多等约 24 秒加上请求耗时，在挂载前设 `BREWFS_UBC_EXTENDED_RETRY=0`
可恢复原重试次数。其他平台默认不增加次数。正常成功的 UBC 写入不经过本地暂存。
合并上传在 Redis 登记前发生连接中断时会使用相同的组和成员重试一次。若上次登记已生效，
重复登记会报冲突，客户端不会擅自使用旧预留。原写入器关闭且后台任务结束后，如果一个切片
最终失败，同一 chunk 中排在它后面、已上传但未能提交的切片也会保存为恢复副本。
`recover` 遇到重叠区间会拒绝自动拼接，需用原文件和校验值核对各段。请保留源文件，
副本不保证包含整份文件。

- 上传及元数据提交成功后删除对应副本。显式取消会清除该活动上传关联的副本。
- 最终失败时，检查 `status --json` 的 `last_error`、`metadata_committed`、`staged_bytes`
  与历史记录。若写入本地也失败，错误会注明 `local backup failed`，此时切勿卸载或清理缓存。
  已关闭、没有在途任务且所有待提交切片均已备份的失败项可转入历史记录，释放内存。
- 每个 `.ubc` 文件包含一行 UTF-8 JSON，随后是 `length` 字节的原始切片数据。头部记录
  `inode`、`chunk_id`、`slice_id`、文件内字节偏移 `offset`、当前写入器的 `write_order`
  及切片内的 `written_ranges`（左闭右开）。`.partial` 表示未完成的副本。
  新写入的 v2 副本还记录每个文件写入器的随机 `writer_session` 和该切片净荷的 `payload_sha256`。
  重新创建写入器会产生新标识，即便路径和 inode 相同。正常上传不计算这项校验和。
  回退前保留能读取 v2 的客户端，旧版工具只能读取 v1。
  恢复时先把副本复制到独立目录，按偏移和有效区间在新文件中重建并核对内容。
  保留期、垃圾回收和提交前写回（CBU）的恢复逻辑均不处理这些文件。
- 数据为明文，请限制缓存目录的访问权限。副本只覆盖失败的切片，可能不足以还原整个文件。
  没有自动过期或重启后自动覆盖原路径的逻辑。确认恢复后再清理本地副本。
  在首次备份完成前退出或崩溃仍可能丢失未提交的写入。

**重挂时自动提取本地数据**。如果已为本机恢复副本预留额外的磁盘空间，并限制了缓存目录的访问权限，
可在挂载前设 `BREWFS_WINFSP_AUTO_SALVAGE=1`。这会增加启动时的读取和校验开销，默认关闭。
客户端只处理本卷已完成的 v2 副本，按 inode 和写入器会话分组，校验每个净荷的 SHA-256。
每组最多 256 个副本，只拼接从偏移 0 开始、无间隙且无重叠的范围，在原备份目录中新建
`recovered-<inode>-<writer_session>.ranges`，保留原副本和已存在的输出。损坏的头部会被跳过，
缺失尾部或已提交范围可能无法从副本中发现。**输出可能只是原文件的前缀**，使用前必须核对
原始长度和整文件 SHA-256。此操作不会回写挂载点、修改 Redis 或上传到对象存储。

### 2.2 用 recover 离线重建文件

仅在确认上传已经最终失败后操作。先记录挂载、文件路径、inode、失败时间和上传状态，
再将同一卷、同一文件、同一次写入的已完成 `.ubc` 副本复制到受限的本地目录。
不要把不同挂载或不同会话的同号 inode 混在一起。卷和会话信息无法从 v1 文件头可靠推断。
新工具仍可读取一组 v1 副本。v2 会验证每个切片的 SHA-256，并拒绝混用不同写入器或 v1 与 v2。
即便同一写入器的多个切片都通过校验，也可能缺少已经提交的范围或尾部。

以下示例使用两个副本。输出路径必须是本地磁盘上尚不存在的文件，父目录应已存在。
命令无需连接 Redis、S3 或运行中的挂载。

```powershell
brewfs-winfsp recover --output C:\Restore\recovered.bin C:\Restore\a.ubc C:\Restore\b.ubc
if ($LASTEXITCODE -ne 0) { throw "Recovery failed" }
Get-FileHash -Algorithm SHA256 -LiteralPath C:\Restore\recovered.bin
```

- 命令按文件内偏移排序，只复制 `written_ranges` 内的数据，在同目录暂存并同步后发布新文件。
  原始副本保留。格式错误、长度不符、区间重叠、inode 不一致和已有目标都会导致失败。
- 默认要求区间从 0 开始连续覆盖。确认缺口确实应为零且知道最后一个有效区间的结束位置时，
  可加 `--sparse-size 17080`（字节，示例值）。最后一个有效区间必须恰好结束于该长度。
  缺口会读作零，不能用此选项找回其他已提交的非零内容。
- 如果有原文件的可信 SHA-256，请在上面的命令中添加 `--expected-sha256 <64位十六进制值>`。
  工具会在发布新文件前计算整文件哈希，不符时失败且不留下目标文件。
  对稀疏文件，这项检查会读取包含空洞的完整逻辑长度。
- 失败切片无法推断整文件哈希和完整长度。即使重建成功，也要核对原始长度、哈希或业务内容。
  验证后再通过普通上传写入一个新路径。保留原文件和副本直至比对完成。

## 3. 架构

### 3.1 上传状态快照（只读）

- **实现**：`src/vfs/io/writer/upload_status.rs` 作为 `writer` 子模块，读取 `DataWriter` /
  `FileWriter` 的私有状态，输出 `FileUploadSnapshot`；由 `DataWriter::upload_snapshots()` 汇总
  （按 `ino` 升序）与 `FileWriter::upload_snapshot()` 单文件查询。
- **锁纪律**：与 `dirty_breakdown()` 相同，先取 `Shared::inner`，再逐个切片锁；在切片锁内一次性
  复制所需字段，聚合在不持锁状态下完成。不修改 writer 状态、不派发/取消任务。
- **数据来源**：`SliceStatus`（`Writable`/`Readonly`/`Uploaded`/`Failed`/`Committed`）、
  `SliceState.uploaded`、`dispatched_end`、`in_flight`、`writeback_persisted_bytes`、`err`、
  `started`/`last_mod`、`Shared.writeback_error()`、`Shared.released`、
  `inode.visible_size()`/`committed_size()`、`chunk.slices`/`recently_committed`。
- **移除事件**：`src/vfs/io/upload_events.rs` 定义 `WriterRemovedEvent`
  （`ino`、移除时快照、原因 `CleanupEvicted` / `Discarded`）与同步非阻塞的 `UploadEventSink`；
  `DataWriter::discard()` 与周期清理在移除 writer 前发出事件，供 monitor 补齐两次采样之间的完成。
- **路径登记**：`PathRegistry`（`src/winfsp/monitor.rs`）在 WinFsp open/create 时登记
  `ino → VFS path`，rename 时按前缀更新，writer 移除时清理。它是 best-effort 的：未打开过的
  文件/跨进程操作可能没有路径，`path`/`name` 可为 `None`；`name` 取路径最后一段。

### 3.2 监控器 `UploadMonitor`

`src/winfsp/monitor.rs` 在挂载时启动（`mount()` 内，挂载前创建 monitor、挂载后启动控制面）：

- **采样**：`BREWFS_WINFSP_UPLOAD_SAMPLE_MS` 控制采样间隔，默认 `100 ms`（范围 20–5000 ms）。
  每次遍历 `upload_snapshots()`，合并到跟踪表；`ino` 消失且非终态时记 `cancelled`。
- **历史**：完成/失败/取消的文件移入历史队列（新的在前）；上限 **512 条**、TTL **600 s**；
  `status` 只展示最近 **20 条** `recent_finished`，`--all` / `list_uploads include_completed=true`
  返回完整历史（当前历史队列范围）。
- **元数据后端探测**：每 **5 s** 探测一次 `meta_ok`（超时 2 s；超过 3 s 未探测视为陈旧，读取
  `status` 时按需刷新）；当前仅探测元数据后端，`data_backend` 只做展示。
- **缓存扫描**：若实例有 `cache_root`，每 **10 s** 统计目录占用（最多访问 200,000 条目），
  结果写入 `cache_bytes`。
- **生命周期**：Ctrl-C 卸载时先关闭控制面、删除实例记录、停止 monitor，再卸载文件系统；
  控制面启动失败只打印警告、不阻塞挂载（此时无法通过 CLI 查询该实例）。
- **采样/探测定时器、历史上限等当前常量见 `monitor.rs` 顶部；最终以代码为准。**

### 3.3 控制通道

当前实现位于 `src/winfsp/control/`：

- **传输**：Windows 命名管道 `\\.\pipe\brewfs-winfsp-<pid>`（`WINFSP_PIPE_PREFIX`）；每条消息
  是一个 JSON 文档，前置 4 字节大端长度（`write_frame`/`read_frame`）；**每个连接只处理一个
  请求-响应**（`status` 每轮轮询新建连接）；服务端写完响应后等待客户端读完后关闭（见下）。
- **服务端**：`server.rs`，`max_instances(64)`、`reject_remote_clients(true)`、首实例
  `first_pipe_instance(true)`；读取请求超时 5 s；`cancel_upload` 的处理超时 15 s，其余 5 s；
  响应上限 8 MiB；错误以 `MonitorResponse::Error { code, message }` 返回（如
  `invalid_request`、`request_too_large`、`read_failed`、`request_timeout`、`handler_timeout`、
  `response_too_large`、`response_encode_failed`）。
- **客户端**：`client.rs`，连接时对 `ERROR_PIPE_BUSY`/`WouldBlock` 做最多 20 次 × 25 ms 重试；
  写帧超时 5 s；等待响应默认 15 s（`DEFAULT_CLIENT_TIMEOUT = WINFSP_CONTROL_LONG_REQUEST_TIMEOUT`，
  以覆盖取消等待）。
- **限额**：请求 ≤ 1 MiB、响应 ≤ 8 MiB、最多 64 个连接；这些常量在 `protocol.rs`，最终以代码为准。
- **233 竞态根因与修复（2026-12-15）**：旧实现在写完响应后调用 `NamedPipeServer::disconnect()`
  （`DisconnectNamedPipe`），该 API 会**丢弃管道缓冲区中尚未被客户端读走的数据**；客户端稍晚读取
  即得到 `ERROR_PIPE_NOT_CONNECTED (os error 233)`。此前 manual mount 的 1/110 瞬时失败、PID 3772
  的 6/6 失败、service 首测 `status` 失败，都是这个竞态，**不是启动慢**。当前实现写完响应后
  **不调用 disconnect**：最多等待 2 s 让客户端读完后关闭句柄（读取 1 字节），再 drop 该管道实例；
  accept 循环仍预先创建下一个实例。临时 `[brewfs-winfsp][control] ...` 调试日志已删除。
  修复后 service 实例 `status --pid` **20/20** 成功（0 失败），`status --json`、`--pid`/`--mount`
  发现均正常，watch 遇错继续逻辑不变。历史数据（旧构建 110 次 1 次失败、另一轮 250/250 成功）
  保留为对照；验证记录见 8.7。
- **稳定性**：`--watch` 模式遇错打印并继续轮询（不退出）。常见排查见 8.5。

### 3.4 实例发现记录

挂载成功后写 `%LOCALAPPDATA%\brewfs\winfsp\<pid>.json`（原子替换：临时文件 + rename）；
Ctrl-C 时尽力删除。字段：`pid`、`version`、`mount_point`、`pipe_name`、`started_at_ms`、
`cache_root`、`data_backend`、`meta_backend`。

- `data_backend` 当前格式：`localfs:<dir>` 或 `s3:<bucket>@<endpoint>`；
- `meta_backend` 当前格式：`<kind>:<url>`，URL 中 `user:pass@` 会被替换为 `***@`（避免
  `status`/记录泄露凭据；S3 凭据不在其中）；
- CLI 读取记录发现实例；读取时清理 PID 已不存在的陈旧记录；`--pid`/`--mount` 选择规则见 3.5。

### 3.5 实例选择

`registry.rs::select_instance(pid, mount)`（当前行为）：

- 给了 `--pid`：只匹配该 PID，找不到即报错；
- 给了 `--mount`：按规范化路径（大小写不敏感、去尾部斜杠）匹配；0 个报错、多个报错；
- 两者都未给：0 个报错；1 个自动选中；多个报错并列出候选（提示 `--pid` 或 `--mount`）。
- `mount` 比较只做字符串规范化，不解析符号链接/8.3 短名；`watch` 在启动时选定实例，不重新
  发现；后续刷新失败时打印错误并继续轮询（不退出）。

## 4. 字段说明

以下字段名/语义按当前 `protocol.rs` 与 `monitor.rs` 整理；**最终 JSON 字段名、可选字段、
时间格式、历史窗口以合并前代码为准**。升级 UI/脚本前请先以 `status --json` 实际输出核对。

### 4.1 文件状态 `UploadPhase`

`writing`、`uploading`、`committing`、`done`、`failed`、`cancelling`、`cancelled`（JSON 为
snake_case）。`cancelling`/`cancelled` 由取消流程与 writer 丢弃事件产生；P0 只读快照本身不产生
这两个状态（`UploadState` 里保留枚举，供 P1 使用）。

### 4.2 每文件 `UploadView`

| 字段 | 类型 | 含义 |
|---|---|---|
| `ino` | int | 文件 inode |
| `path` / `name` | string? | best-effort VFS 路径/文件名；可能缺失或过期 |
| `state` | enum | 见 4.1 / 第 5 节 |
| `logical_size` | u64 | 文件逻辑大小（`inode.file_size()`） |
| `committed_size` | u64 | 已提交元数据大小（`inode.committed_size()`） |
| `total_bytes` | u64 | 进度分母：`max(logical_size, committed_size + uncommitted_written_bytes)` |
| `confirmed_bytes` | u64 | 已确认字节：`min(total, committed_size - committed_pending_bytes + uncommitted_uploaded_bytes)` |
| `uploaded_bytes` | u64 | 已确认上传的切片字节（按切片长度封顶） |
| `pending_upload_bytes` | u64 | 尚未确认上传的字节（含未派发数据） |
| `inflight_bytes` | u64 | 已派发但未确认的字节（`min(dispatched_end * block_size, len) - min(uploaded, len)`） |
| `staged_bytes` | u64 | 已持久化到本地写回暂存的字节（按切片长度封顶） |
| `written_bytes` | u64 | 跟踪中的切片总长度（含 `recently_committed` 宽限窗口） |
| `progress` | f64 | 0.0–1.0：`confirmed_bytes / total_bytes`（`total_bytes == 0` 时：`done` 为 1.0，否则 0.0） |
| `rate_bytes_per_sec` | f64 | 已确认字节速率：每采样间隔瞬时速率与旧值的 EMA（0.7 旧 + 0.3 新）；初始 0 |
| `eta_ms` | u64? | 待处理且速率 > 1024 B/s 时按剩余字节/速率估算；否则 `None` |
| `chunks` | u32 | 仍被 writer 跟踪的 chunk 数 |
| `slices` | object | 各状态切片数：`writable`/`readonly`/`uploaded`/`failed`/`committed` |
| `metadata_committed` | bool | 是否已无存活切片（所有 chunk 的 `slices` 为空；`recently_committed` 可能仍保留） |
| `active_handles` | bool | 是否仍有打开的写句柄（`!released`） |
| `last_error` | string? | 首个写回/切片错误（`writeback_error()` 或首个切片 `err`） |
| `started_at_ms` | i64 | 首次观测到的时间：快照最早切片创建时间（若有），否则 monitor 首次见到的时间 |
| `updated_at_ms` | i64 | `max(monitor 当前时间, 快照最近切片修改时间)` |
| `upload_done_at_ms` | i64? | 数据上传首次确认完成的时间；回退到 writing/uploading 时清空 |
| `completed_at_ms` | i64? | 文件首次被观测为 `done` 的时间 |
| `finished_at_ms` | i64? | 文件首次进入任一终态（`done`/`failed`/`cancelled`）的时间 |

> 关键公式与口径（当前实现）：
> - `uploaded_bytes + pending_upload_bytes == written_bytes`（正常上传期间）；
> - 已提交前缀在 `CommitBeforeUpload` 下按 `committed_size - committed_pending_bytes` 计入
>   `confirmed_bytes`，因此只有真正上传完成的部分计入进度；`UploadBeforeCommit` 下未提交
>   切片按 `uncommitted_uploaded_bytes` 计入；
> - `progress` 在 `total_bytes == 0` 时按终态给 1.0 或 0.0（空文件完成后为 100%）；
> - **观察限制**：快照是逐文件 best-effort、非跨文件原子；多 chunk 并发提交时 `committed_size`
>   可能被较小的后提交值覆盖，因此 `total_bytes` 取 `max(logical_size, committed_size +
>   uncommitted_written_bytes)` 兜底（实测正常）；
> - 更细的字节拆分/公式以 `upload_status.rs` 与 `monitor.rs` 为准；排障时优先看
>   `uploaded_bytes`/`pending_upload_bytes`/`inflight_bytes`/`staged_bytes` 原始值。
>
> **完成后字段变化**：文件完成并被回收后，切片不再被跟踪，`uploaded_bytes`/`written_bytes`/
> `pending_upload_bytes`/`inflight_bytes`/`slices.*` 可能为 0，而 `logical_size`/`committed_size`/
> `total_bytes`/`confirmed_bytes` 保留已提交大小，`metadata_committed=true`、`progress=1.0`
> （`total_bytes == 0` 的空文件同样按 done 给 1.0）。因此不能仅凭 `uploaded_bytes=0` 判断
> 「未上传」；判断完成以 `state=done`（或 `completed_at_ms`/`all_done_at_ms`）为准。

### 4.3 汇总 `UploadsSummary`

| 字段 | 含义 |
|---|---|
| `window_ms` | 汇总窗口；当前实现为 **60,000 ms**（60 s），以最终代码为准 |
| `active` | 当前仍被 monitor 跟踪的活跃文件数（`state.active.len()`） |
| `pending` | 仍需工作的活跃文件数（`writing` + `uploading` + `committing`） |
| `writing` / `uploading` / `committing` / `failed` / `cancelled` | 各状态计数（`failed`/`cancelled` 含窗口内历史条目） |
| `completed_total` | 挂载启动以来观测到 `done` 的累计文件数（每次进入 `done` 计 1 次） |
| `finished_recent` | 汇总窗口内完成（done/failed/cancelled）的文件数 |
| `total_bytes` / `confirmed_bytes` | 窗口内总字节 / 已确认字节（活跃 + 窗口内历史） |
| `pending_upload_bytes` / `inflight_bytes` / `staged_bytes` | 仅活跃文件的对应字节汇总 |
| `progress` | 0.0–1.0：`confirmed_bytes / total_bytes`；`total_bytes == 0` 且无待处理/失败时为 1.0 |
| `last_upload_done_at_ms` | 最近一次确认上传完成时间 |
| `last_completed_at_ms` | 最近一次文件达到 `done` 的时间 |
| `all_done_at_ms` | `pending == 0 && failed == 0` 且最近终态为 `done` 时，取该完成时间；否则 `None` |
| `last_error` | 最近错误（活跃或窗口内历史中时间最新的错误） |

> `all_done_at_ms` 是验收「全部完成时刻」的主字段：批量复制结束后它等于最后完成文件的
> `finished_at_ms`（monitor 采样/事件时间），而不是客户端复制返回时间。P0 实测中
> `all_done_at_ms == last_completed_at_ms == last_upload_done_at_ms`（8.6）。若历史中存在
> `failed` 或最近终态为 `cancelled`，可能为 `None`，需结合 `failed`/`cancelled`/`last_error` 判断。

### 4.4 实例状态 `InstanceStatus`

`pid`、`version`、`mount_point`、`pipe_name`、`started_at_ms`、`uptime_ms`、`cache_root`、
`cache_bytes`、`data_backend`、`meta_backend`、`backend`（`meta_ok`、`meta_latency_ms`、
`meta_error`、`checked_at_ms`）、`uploads`（`UploadsSummary`）、`active`（当前跟踪中的
`UploadView`，**可能包含尚未被回收的终态文件**）、`recent_finished`（最近 20 条历史，新的在前）、
`generated_at_ms`。

> `backend` 当前只探测元数据后端；S3/数据后端探测若最终提供，以代码为准。`cache_bytes`
> 首次扫描前可能为空（`None`），扫描上限 200,000 条目。

### 4.5 运行时实例记录 `InstanceRecord`

`%LOCALAPPDATA%\brewfs\winfsp\<pid>.json`：`pid`、`version`、`mount_point`、`pipe_name`、
`started_at_ms`、`cache_root`、`data_backend`、`meta_backend`。见 3.4。

## 5. 状态机

当前快照实现按如下**优先级**判定文件状态（`upload_status.rs::resolve_upload_state`）：

1. `last_error` 存在 → `failed`（错误优先于一切，包括仍打开句柄）；
2. 仍有打开写句柄（`active_handles == true`）→ `writing`；
3. 无待传、无在途数据（`pending_upload_bytes == 0 && inflight_bytes == 0`）：
   - `metadata_committed == true` → `done`；
   - 否则 → `committing`；
4. 其他 → `uploading`。

监控层再叠加：取消清理期间通过 `state_override` 显示 `cancelling`；writer 被丢弃（`Discarded`）
且快照非 `done` 时记 `cancelled`；文件从跟踪表消失且非终态时记 `cancelled`。

```text
                 ┌─────────────── last_error ───────────────► failed
                 │
write/flush ──► writing ──(close handles + pending>0)──► uploading ──(upload acked, meta pending)──► committing ──(meta committed)──► done
                    ▲                                      │                                              │
                    └──(仍有打开句柄时，flush 完成也保持 writing)──┘                                      └──(失败)──► failed
  cancel accepted ──► cancelling ──(清理完成/请求返回)──► cancelled        （P1；取消/丢弃事件也会把非终态消失记为 cancelled）
```

要点（与当前实现一致，供 UI/验收使用）：

- **打开的写句柄会保持 `writing`**：即使 `flush()` 已完成、`uploaded_bytes == written_bytes` 且
  `metadata_committed == true`，只要写句柄未释放（`active_handles == true`），状态仍为 `writing`；
  句柄关闭/释放后才转为 `done`。UI 若只看 `state` 会误以为「还没传完」，应同时看
  `uploaded_bytes`、`confirmed_bytes`、`pending_upload_bytes`。典型复制工具在关闭文件后才会
  看到 `done`。
- **`done` 的判定**：当前快照要求句柄已释放且 `metadata_committed`（无存活切片）；`done` 后
  文件可能仍留在 `active` 中直到被回收，随后进入 `recent_finished`/历史。
- **空文件**：无打开句柄时可为 `done`（`metadata_committed == true`），`started_at_ms` 可能为 0；
  `progress` 对 `total_bytes == 0` 且 `done` 返回 1.0；以实际字段为准。
- **`failed`**：`last_error` 非空时显示为 `failed` 并记录 `finished_at_ms`；若错误被清除且状态
  恢复为 `writing`/`uploading`/`committing`，monitor 会重置终态标记（可能重新计数）。
- **`cancelling` / `cancelled`**：取消清理期间 `status` 可观察到 `cancelling`（`state_override`）；
  当前 P1 实现在取消请求内完成清理后通常直接返回/记录 `cancelled`。取消后：
  - 该 ino 的 WinFsp `write` 返回 `STATUS_CANCELLED`（对应用户态 `ERROR_OPERATION_ABORTED`），
    VFS 层同样拒绝新写入；
  - `flush` 对已取消的 ino 直接成功（无脏数据可刷），避免复制工具 close 路径卡住；
  - 有打开句柄时 fence 保留到句柄关闭，句柄关闭/回收后清理该 ino 的取消标记；
  - 在途块导致的迟到 PUT 由两遍删除兜底（见 7.2）；存在在途块时取消额外耗时约 0.5 s。
  - 重复取消/已完成/不存在的精确响应见 7.3、6.1。
- **单调性**：正常上传期间 `uploaded_bytes`/`confirmed_bytes` 应单调不减并收敛到总量；截断/覆盖写/
  取消可能导致回退或条目移除。进度条应允许「重置/移除」，不能假设永久单调。
- **进度分母**：`total_bytes` 由 `logical_size` 与「已提交 + 未提交跟踪字节」取较大者；空文件、
  截断、稀疏写等边界以最终代码为准。

> 取消迁移、终态保留时长（当前 512 条 / 600 s）、`failed` 重试与历史窗口属于最终实现细节，
> 以代码为准；状态语义按本节与第 7 节验收。

## 6. 控制协议与 CLI

### 6.1 请求/响应（当前协议）

请求为 `{"type":"<variant>", ...}`，响应为 `{"type":"<variant>", ...}`（`snake_case`）：

| 请求 | 示例 | 响应 |
|---|---|---|
| `ping` | `{"type":"ping"}` | `{"type":"pong","pid":...,"version":"..."}` |
| `get_status` | `{"type":"get_status"}` | `{"type":"status","status":{...InstanceStatus...}}` |
| `list_uploads` | `{"type":"list_uploads","include_completed":true}` | `{"type":"uploads","payload":{"generated_at_ms":...,"summary":{...},"files":[...]}}` |
| `get_upload` | `{"type":"get_upload","ino":105}` | `{"type":"upload","file":{...UploadView...},"summary":{...}}`（未知 ino/不在跟踪表时 `file` 为 null） |
| `cancel_upload` | `{"type":"cancel_upload","ino":105}` 或 `{"type":"cancel_upload","path":"/batch2/small-001.bin"}` | `{"type":"cancel","result":{"ino":...,"path":...,"accepted":true,"state":"cancelled","already_completed":false,"message":"..."}}` |
| 错误 | — | `{"type":"error","code":"...","message":"..."}` |

当前取消语义（`monitor.rs::handle_cancel` + `VFS::cancel_upload`；2026-12-15 实测）：

- 找不到 ino/path，或当前不在 monitor 跟踪表且无路径登记 → `error("not_found",
  "no upload matches the requested inode/path")`（CLI rc=1）；已完成文件若不在当前 monitor 历史
  （进程重启或历史淘汰），按路径取消也返回 `not_found`；
- 当前状态已是 `done` → `cancel` 结果 `accepted=false, state=done, already_completed=true,
  message="upload already completed"`（`--ino` 与 `--path` 均如此；CLI rc=0，不删除已完成文件）；
- 当前状态已是 `cancelling`/`cancelled` → `accepted=true, state=当前状态, already_completed=false,
  message="upload cancellation already requested"`（幂等；CLI rc=0；VFS 层对仍在
  `cancelled_uploads` 的 ino 也返回 `accepted=true, state=cancelled, message="upload already cancelled"`）；
- 其余进入取消：P1 实现在请求内完成清理（等待在途任务上限 5 s；有在途块时两遍删除额外约 0.5 s；
  控制请求超时 15 s），随后返回 `accepted=true, state=cancelled, already_completed=false`，
  `message` 形如 `cancelled ino ...: slices_deleted=... blocks_deleted=... committed_chunks=...
  coalesced_skipped=... metadata_removed=... unlink=ok tasks_idle=...`（有警告时追加
  `; warnings=...`）；实测示例见 8.8；
- VFS 层对已完成但 writer 仍短暂保留的 ino 也返回 `accepted=false, already_completed=true,
  state=done, message="upload already completed"`；无活动 writer 时返回 `accepted=false,
  already_completed=true, state=done, message="no in-flight upload for this inode"`；
- 路径已变化、仍有硬链接、在途任务未及时退出或清理失败会返回 `cancel_failed`。
- 当前协议**没有**显式 `mode` 参数；语义按当前 `WriteBackMode` 决定（第 7 节）。若最终增加
  `mode` 枚举，以最终代码为准。

> 当前 P1 在请求内完成清理并返回 `cancelled`（而非 `cancelling`）；`cancelling` 仅在清理进行中
> 由 `status` 观察到。monitor 的 `history`/`completed_total` 按进程生命周期：重启后
> `completed_total=0`、历史清空；汇总窗口 60 s、历史 512 条（TTL 600 s）、`recent_finished` 展示
> 20 条。错误码当前可见 `not_found`、`cancel_failed` 及 3.3 传输层错误；打开句柄/`CommitBeforeUpload`
> 的边界语义以最终代码为准。

### 6.2 CLI：`status` 与 `cancel`

```powershell
# 一次性查看当前实例（人类可读）
brewfs-winfsp status

# 持续轮询（默认每 250 ms；Ctrl-C 退出；TTY 下清屏重绘）
brewfs-winfsp status --watch
brewfs-winfsp status --watch --interval-ms 500

# 机器可读 JSON（非 watch 输出 pretty JSON；--watch --json 每行一个 JSON）
brewfs-winfsp status --json
brewfs-winfsp status --watch --json

# 列出完整历史（active + 全部最近历史；--json 时输出 UploadsPayload）
brewfs-winfsp status --all
brewfs-winfsp status --all --json

# 多实例时按 PID / 挂载点选择
brewfs-winfsp status --pid 25576
brewfs-winfsp status --mount C:\Users\Lenovo\Desktop\BrewFS-Test

# 取消上传（必须给 --ino 或 --path 之一；清理完成后返回请求处理结果）
brewfs-winfsp cancel --ino 105
brewfs-winfsp cancel --path /batch2/small-001.bin --json
brewfs-winfsp cancel --ino 105 --pid 25576

# 已完成文件：accepted=false / already_completed=true（rc=0）
brewfs-winfsp cancel --path '/done-test/small-001.bin' --json

# 不存在或不在当前 monitor 历史：控制错误 not_found（rc=1）
brewfs-winfsp cancel --ino 999999
```

参数（当前 `cli.rs`）：

- `status`：`--json`、`--watch`、`--interval-ms <ms>`（默认 250，最小 20）、`--pid <pid>`、
  `--mount <path>`、`--all`；
- `cancel`：`--ino <ino>` / `--path <path>`（至少一个；两者都给时当前 `resolve_ino` 优先用
  `ino`）、`--json`、`--pid`、`--mount`；
- 退出码：一般错误/连接失败非 0；`cancel` 在 `accepted` 或 `already_completed` 为真时返回 0，
  否则报错（`cancel was not accepted: ...`）。
- `--path` 使用 **VFS 路径**（即 `status --json` 中的 `path`，如 `/batch2/small-001.bin`），不是
  Windows 挂载点下的完整路径；路径匹配为 best-effort（依赖 `PathRegistry`），找不到时回退到
  路径登记表。`--ino` 与 `--path` 同时给时当前优先 `--ino`。
- **轮询语义**：`status --watch` 是**轮询**（默认 250 ms，`--interval-ms` 可调，最小 20 ms），
  不是推送订阅；`--watch --json` 每个刷新周期输出**一行 JSON**（NDJSON）；非 watch 的 `--json`
  输出 pretty-printed JSON。`--watch` 在启动时选定实例，不重新发现；刷新失败时打印错误并
  继续轮询（不退出）。旧构建曾出现 110 次轮询 1 次瞬时失败（233 竞态，3.3 已修复；修复后
  service 实例 20/20 成功）；消费脚本仍应容忍偶发单次连接错误。
- 取消是带清理的请求：P1 当前实现在 `cancel` 返回时清理已完成（返回 `state=cancelled`；在途块
  两遍删除额外约 0.5 s），清理期间 `status` 可观察到 `cancelling`；`cancel --json` 输出
  `CancelResult` 对象（`ino`/`path`/`accepted`/`state`/`already_completed`/`message`），`message`
  含清理计数与 warnings。返回码/消息实测见 7.3、8.8；终态也可通过 `status`/`--json` 观察
  （文件进入 `recent_finished` 或消失）。

**人类可读输出示意**（当前 `render_human` 布局；列宽/数值以实际输出为准）：

```text
BrewFS WinFsp upload monitor
  instance : pid 25576  mount C:\Users\Lenovo\Desktop\BrewFS-Test  version 0.1.2
  uptime   : 2m00s  started 2026-12-15 14:20:00.000
  backends : data=s3:brewfs-manual-20261215-1322@http://172.30.252.28:9002  meta=redis:redis://***@172.30.252.28:16379/8  meta_health=ok 2ms
  cache    : D:\winfsp-manual-cache-1322\flat\<hash> (98.4 MB)
  uploads  : active=2 pending=1 (writing=1 uploading=1 committing=0) failed=0 cancelled=0
             confirmed=1.2 GB / total=1.5 GB (80.0%)  pending=300 MB  inflight=128 MB  staged=0 B
             completed_total=99 finished_recent=100 last_upload_done=14:20:03.153 last_completed=14:20:03.400 all_done=-
  generated: 2026-12-15 14:20:05.000

Active uploads:
       INO  STATE       PROGRESS                       CONFIRMED / TOTAL          PENDING         RATE      ETA  PATH
       105  uploading   [########----]  75.0%     768 MB / 1.00 GB            256 MB      120 MB/s     2.1s  large1g.bin

Recent finished:
       INO  STATE       PROGRESS                       CONFIRMED / TOTAL          PENDING         RATE      ETA  PATH
       104  done        [############] 100.0%     1.00 GB / 1.00 GB              0 B      660 B/s        -  /p0run-2/large1g.bin
```

> `Recent finished` 仅在 `recent_finished` 非空时出现（最多 20 行）；`--all` 会把全部历史按
> active / finished 拆分展示。已完成后 JSON 中切片字段可能为 0，见 4.2。

**`--json` 输出示意**（直接是 `InstanceStatus`，不是 `{"type":"status"}` 包装；省略部分字段，
字段名/可选性以最终代码为准）：

```json
{
  "pid": 25576,
  "version": "0.1.2",
  "mount_point": "C:\\Users\\Lenovo\\Desktop\\BrewFS-Test",
  "pipe_name": "\\\\.\\pipe\\brewfs-winfsp-25576",
  "started_at_ms": 1790000000000,
  "uptime_ms": 120000,
  "cache_root": "D:\\winfsp-manual-cache-1322\\flat\\<hash>",
  "cache_bytes": 103135310,
  "data_backend": "s3:brewfs-manual-20261215-1322@http://172.30.252.28:9002",
  "meta_backend": "redis:redis://***@172.30.252.28:16379/8",
  "backend": {
    "meta_ok": true,
    "meta_latency_ms": 2,
    "meta_error": null,
    "checked_at_ms": 1790000120000
  },
  "uploads": {
    "window_ms": 60000,
    "active": 1,
    "pending": 1,
    "writing": 0,
    "uploading": 1,
    "committing": 0,
    "failed": 0,
    "cancelled": 0,
    "completed_total": 99,
    "finished_recent": 100,
    "total_bytes": 1073741824,
    "confirmed_bytes": 805306368,
    "pending_upload_bytes": 268435456,
    "inflight_bytes": 134217728,
    "staged_bytes": 0,
    "progress": 0.75,
    "last_upload_done_at_ms": 1790000119000,
    "last_completed_at_ms": 1790000119000,
    "all_done_at_ms": null,
    "last_error": null
  },
  "active": [
    {
      "ino": 105,
      "path": "/large1g.bin",
      "name": "large1g.bin",
      "state": "uploading",
      "logical_size": 1073741824,
      "committed_size": 0,
      "total_bytes": 1073741824,
      "confirmed_bytes": 805306368,
      "uploaded_bytes": 805306368,
      "pending_upload_bytes": 268435456,
      "inflight_bytes": 134217728,
      "staged_bytes": 0,
      "written_bytes": 1073741824,
      "progress": 0.75,
      "rate_bytes_per_sec": 125829120.0,
      "eta_ms": 2133,
      "chunks": 4,
      "slices": {"writable": 0, "readonly": 1, "uploaded": 2, "failed": 0, "committed": 0},
      "metadata_committed": false,
      "active_handles": false,
      "last_error": null,
      "started_at_ms": 1790000100000,
      "updated_at_ms": 1790000120000,
      "upload_done_at_ms": null,
      "completed_at_ms": null,
      "finished_at_ms": null
    }
  ],
  "recent_finished": [],
  "generated_at_ms": 1790000120000
}
```

> 该 JSON 为结构示意（数值非真实采样；真实采样见 8.6）；`--all --json` 输出 `UploadsPayload`
> （`generated_at_ms`、`summary`、`files`）。最终字段、历史保留、`all_done_at_ms` 判定与时间格式
> 以代码为准。

## 7. 异步取消上传

### 7.1 语义按写回模式分流

| 模式 | 取消时的状态 | 取消语义 | 其他客户端可见性 |
|---|---|---|---|
| `UploadBeforeCommit`（**默认，P1 已实现/验收主场景**） | 元数据尚未提交 | 中止在途上传 + 丢弃本地脏数据 + 删除写回暂存记录 + 删除名字空间条目 + 删除对象 | 其他客户端从未看到该文件 |
| 已提交前缀 / `CommitBeforeUpload` | 部分或全部元数据已提交 | 停止后续上传 + 删除已上传对象 + 删除元数据 + 删除名字空间条目 | **其他客户端可能已读到该文件**；跨客户端已读/已缓存可见性仍在 P2 完善中 |

说明：

- 默认模式为 `UploadBeforeCommit`（`WriteBackMode`；环境变量
  `BREWFS_WRITEBACK_MODE=commit_before_upload|writeback|s3_writeback` 可切换，具体见配置文档）。
  当前取消请求没有显式 `mode` 参数，语义跟随当前卷模式；**默认模式是已实现/验收主场景**。
- 在默认模式下，若部分切片/前缀已经提交（大文件分块提交、并发上传完成的部分），取消同样会
  删除已提交前缀的元数据与对象（见 7.2）。
- `CommitBeforeUpload` 下当前取消同样执行「停后续上传 + 删已上传对象 + 删元数据 + 删名字空间」；
  但**跨客户端已读/已缓存可见性尚未完善（P2 待做）**：其他客户端可能短时读到已删数据或 MISS；
  元数据 TTL / open-file cache 与读缓存失效策略见 7.5。该模式下的取消是破坏性的，需明确知情。
- 是否提供「仅停止上传、保留已提交前缀」的第三种模式以最终代码为准。

### 7.2 取消流程（当前 P1 实现）

取消请求由监控层接受后调用 `VFS::cancel_upload`；**当前实现在请求内同步执行清理**（等待在途
任务上限 5 s；控制请求超时 15 s；存在在途块时执行两遍删除，见步骤 6），完成后返回
`state=cancelled`；清理期间 `status` 通过 `state_override` 可观察到 `cancelling`。

1. **校验并摘除目录项**：先检查删除权限，在元数据事务内确认原路径仍指向目标 inode 且为最后一个链接。
   校验失败时终止取消，保留文件和写回状态。成功后不产生可恢复的回收站条目。
   **标记取消**：`writer.begin_cancel()` 置 `cancel_requested` 与 `publication_freezing`，
   `inode.bump_data_epoch()`，并唤醒 `flush_notify`/`write_notify`/`recent_pending_upload`；
   `try_commit` 等看到取消后跳过元数据发布并标记已提交，让 flush 等待者退出；阻止新冻结/自动
   flush 再次派发。
2. **拒绝新写入**：`cancelled_uploads` 记录该 ino；WinFsp `write` 返回 `STATUS_CANCELLED`
   （对应用户态 `ERROR_OPERATION_ABORTED`），VFS `write` 同样拒绝；`flush` 对已取消 ino 直接
   成功，保证复制工具 close 路径快速完成。
3. **中止在途任务**：`wait_cancel_idle(5 s)` 等待该 writer 的 upload/commit 任务退出（`active`
   计数 + `Notify`）；上传/提交任务检查取消标志并中止，drop future 触发
   `MultipartCleanupGuard` → `AbortMultipartUpload`。超过 5 s 后返回错误并继续拒绝写入。
4. **收集待清理数据**：在释放 writer 之前记录内存切片及文件长度。
5. **丢弃本地状态**：`forget_writeback_for_inode(ino)` 删除 `cache.root/dirty` 中该 ino 的写回
   暂存记录（`FsWriteBackCache::remove_for_inode`；否则崩溃恢复会复活）；`DataWriter::discard(ino)`
   丢弃内存 writer（并发出 `Discarded` 事件）；`reader.invalidate_all(ino)` 失效读缓存。
6. **删除对象（两遍删除）**：收集内存切片（`cancel_slices`）与已提交前缀（按 chunk `get_slices`，
   `invalidate_chunk_slices` 后），对**非合并切片**调用
   `delete_range((slice_id, 0), ceil(length / block_size))`；**合并切片**
   （`chunks-coalesced-v1/{group}/0` / `coalesce::decode_id`）**不直接删除**，计入
   `coalesced_skipped`，留给 GC/compaction（同一 group 最多 32 个成员，需 ledger 证明全部退休）。
   **迟到 PUT 竞态与修复**：abort upload future 不能撤回已经发出的 PUT；迟到 PUT 可能在第一遍
   DELETE 中间/之后落盘（旧构建 p1run-2 的 nginx 顺序：`DELETE 3667/0` → `PUT 3667/1..7、
   3668/0..1` → `PUT 3667/0` → `DELETE 3667/1..7...`，审计发现残留 `chunks-v2/3667/0`）。
   当前实现检测 `had_inflight`（任一内存切片 `slice_id.is_some() && uploaded < length`）：若存在，
   第一遍删除后 `sleep 500 ms`，再对全部 non-coalesced 切片重复 `delete_range`（幂等）；
   `slices_deleted`/`blocks_deleted` 只按第一遍计数；错误带 `pass=0/1`。
7. **清理元数据**：`remove_inode_chunks`（Redis 删除该 ino 的 chunk 列表/版本 key
   `c{ino}_{idx}`、`:v`）→ `remove_file_metadata`（node / `delslices` / xattr；仅当 unlink 成功）
   → 再次失效切片缓存。
8. **清理 fence**：若该 ino 已无打开句柄，移除 `cancelled_uploads`；否则 fence 保留到句柄关闭，
   由 inode 退休路径清除。返回 `CancelResult`，`message` 汇总计数：
   `slices_deleted`、`blocks_deleted`、`committed_chunks`、`coalesced_skipped`、
   `metadata_removed`、`unlink`、`tasks_idle`。

> 清理失败时检查错误和本地写回记录。取消流程没有独立的持久化重试日志，崩溃或极迟的 PUT 仍有可能留下孤立对象。
> 取消延迟：存在在途切片时两遍删除增加约 0.5 s 窗口 + 第二遍 DELETE；p1run-3 从发起取消到响应
> 在秒级（首遍 15:55:10、二遍 15:55:11），见 8.8。

### 7.3 幂等与重入

- **进行中（`--ino` 或 `--path`）**：`accepted=true`、`state=cancelled`、`already_completed=false`，
  返回清理计数（`slices_deleted`/`blocks_deleted`/`committed_chunks`/`coalesced_skipped`/
  `metadata_removed`/`unlink`/`tasks_idle`；`warnings` 可选）；CLI rc=0。
- **重复取消**：监控层当前为 `cancelling`/`cancelled` 时返回 `accepted=true`、`state=cancelled`、
  `already_completed=false`、`message="upload cancellation already requested"`（CLI rc=0）；
  VFS 层对仍在 `cancelled_uploads` 的 ino 返回 `accepted=true, state=cancelled,
  message="upload already cancelled"`；不会重复删除。
- **已完成**：`cancel --path '/done-test/small-001.bin'` 或 `--ino 107` 返回 `accepted=false,
  state=done, already_completed=true, message="upload already completed"`（CLI rc=0），不删除已提交
  数据；VFS 层对已完成但 writer 仍短暂保留的 ino 也快速返回已完成为准（不会误删）。
- **不存在 / 历史已淘汰**：`cancel --ino 999999`（或不在当前 monitor 历史的路径）→ 控制错误
  `not_found`：`"no upload matches the requested inode/path"`（CLI rc=1）。已完成文件若不在当前
  monitor 历史（monitor 重启或历史淘汰），按路径取消也返回 `not_found`。
- **无活动 writer（VFS 兜底）**：`accepted=false, already_completed=true, state=done,
  message="no in-flight upload for this inode"`。
- **清理失败**：返回 `cancel_failed`，应检查文件路径、写回记录和后端错误。
- 取消后仍收到迟到的上传完成/提交回调时，由取消标志/epoch 拒绝复活元数据或对象；迟到 PUT 由
  两遍删除覆盖（7.2）。
- monitor 的 `history` / `completed_total` 按进程生命周期重置（重启后 `completed_total=0`、
  历史清空）；汇总窗口 60 s、历史 512 条/TTL 600 s。

### 7.4 崩溃恢复

- **不复活**：取消流程先删除写回暂存记录（`remove_for_inode`）与 writer，并删除元数据/对象；
  重启后 writer 与 writeback 记录已不存在、元数据已删，因此文件不会复活。
- **实测（p1run-3 后 service 停止→重启）**：`/p1run-3/large1g.bin` 不存在（不复活）；
  `svcrun-1` 100 文件 0 哈希不一致；`done-test/small-001.bin` 哈希一致。
- **中途崩溃**：若进程在取消中途崩溃，已删除的部分不会恢复；残留元数据/对象由既有
  GC/compaction（含未提交切片/孤儿索引清理）兜底。当前实现不写独立取消日志；若需更强保证，
  以最终代码/GC 策略为准。
- 重启后验收应验证：挂载点无该文件；`chunks-v2` 无该 ino 对象（合并对象在 `chunks-coalesced-v1`
  中由 GC 处理）；Redis 无 `u{slice}` / `uc_pending_idx` / `uc_orphan_idx` 残留（立即或经既有
  清理/GC 收敛）；本地 `dirty/` 无该 ino 记录；其余文件哈希不变。

### 7.5 并发与语义边界

- **仍有打开的写句柄**：取消后该 ino 的新写入被拒绝（WinFsp `write` 返回
  `STATUS_CANCELLED` → `ERROR_OPERATION_ABORTED`；VFS 层也拒绝）；`flush` 直接成功以避免 close
  卡住；句柄最终关闭/回收后清理 inode 状态与 fence。取消本身不会等待句柄关闭（只等待在途任务
  最多 5 s）。
- **不影响其他文件**：取消只针对目标 ino；其他文件的上传/哈希/状态不受影响。
- **共享合并对象**：取消不直接删除 `chunks-coalesced-v1` 共享合并对象，只计入
  `coalesced_skipped` 并交给 GC/compaction，避免误删其他 ino 的数据；非合并切片直删。验收需用
  共享对象用例验证其他文件仍可读且哈希不变。
- **跨客户端**：其他客户端可能已缓存旧属性/已读到已提交数据；元数据 TTL（默认 5 s）与
  打开文件属性缓存（默认 5 s）及内核各自的有效期决定陈旧窗口。`commit_before_upload` 下的跨客户端
  已读/已缓存可见性（短时读到已删数据或 MISS）属于 **P2 待完善**；读缓存失效按既有策略
  （新 bucket / access key / `purge.sh`），不会主动清其他客户端本地缓存。
- **不产生悬挂 multipart**：中止在途上传通过 drop future 触发 `MultipartCleanupGuard` →
  `AbortMultipartUpload`；验收可检查 RustFS/对象存储侧未完成 multipart。
- **不产生 close/flush 死锁**：等待在途任务有 5 s 上限；flush 对已取消 ino 直接成功；并发
  close/flush/写请求不得永久阻塞。

## 8. 验收方法

> 以下脚本为工作区辅助文件（未入库；见 [winfsp-handoff.md](winfsp-handoff.md) 第 3.1 节）：
> `upload-burst-window.py`、`recopy-batch2.ps1`、`wsl-audit-names.sh`、`wait-nginx-quiet.sh`。
> 验收环境为单客户端桌面目录挂载 → nginx 9002 → RustFS 1.0.7（或对应测试栈），卷与 Redis DB
> 独立，避免历史缓存污染。

### 8.1 P0：上传监控（只读）

1. **小文件批次**：复制 100 个小文件（建议用 `batch2` 源；先确认 100/100 落地与哈希，避免与
   已记录的偶发复制丢文件混淆）；用 `brewfs-winfsp status --watch` / `--json` 观察。验收：
   - 所有文件完成后 `uploads.all_done_at_ms` 非空，与 `upload-burst-window.py` 给出的远端窗口末
     时刻误差 ≤ 1 s（注意 `all_done_at_ms` 为毫秒 Unix 时间；参考 `completed_total`、
     `finished_recent`、`pending=0`、`failed=0`）；
   - 每个文件 `progress`/`confirmed_bytes` 单调收敛到 100%，`pending_upload_bytes`/
     `inflight_bytes` 最终为 0；
   - 目标哈希 100/100 与源一致；`--all` 能看到完整历史（当前上限 512 条 / 600 s）。
2. **大文件**：复制 1 GiB 单文件；`--watch` 应显示持续上升的进度；客户端复制返回后文件仍以
   `writing`/`uploading` 存在（句柄关闭前后按第 5 节语义），直到远端上传与元数据提交完成才
   `done`；`all_done_at_ms` 与远端窗口（参考 2026-12-15：单客户端 1 GiB 窗口 2.059 s，≈521.5 MB/s）
   吻合（≤ 1 s）；回读 SHA-256 一致；`upload_done_at_ms` ≤ `completed_at_ms` ≤ `finished_at_ms`
   （以实际观测为准）。
3. **多实例/无实例**：多挂载时未指定 `--pid`/`--mount` 应报错并列出候选；指定后正确命中；
   无实例/陈旧记录应给出明确提示或自动清理；`--json` 可被 JSON 解析器解析、字段与第 4 节一致；
   `--watch --json` 每个周期输出一行 JSON。
4. **零行为变更**：监控开启前后，上传时序/对象形状（PUT 数、`chunks-v2` 布局）与哈希不变；
   不引入新的锁竞争/性能回退（对比基线）；`cargo test --workspace --lib --bins` 与 CI 门禁通过。

> 已知干扰：首次手动复制 100 个小文件曾只落地 99 个（`small-001.bin` 未创建；nginx 只有 99 个
> PUT），属已记录的偶发复制丢文件现象（后续 30 批 / 3,000 文件复测未复现）；`batch2` 整批
> 100/100 成功。P0 验收必须核对落地数量与哈希，不能把缺文件误判为监控/上传完成判定问题。

### 8.2 P1：取消（默认 `UploadBeforeCommit`）

启动一个 1 GiB（或限速、或足够慢的）上传，在途时通过 `brewfs-winfsp cancel --ino <ino>` /
`--path <path>`（或直接控制协议 `cancel_upload`）取消；检查（**已实测，记录见 8.8**）：

- `cancel` 返回 `accepted=true, state=cancelled`，`message` 含 `slices_deleted`/`blocks_deleted`/
  `committed_chunks`/`coalesced_skipped`/`metadata_removed`/`unlink`/`tasks_idle` 及 `warnings`；
- **两遍删除**：有在途块时必须验证第二遍 DELETE 覆盖迟到 PUT、`chunks-v2` 无残留；
  `slices_deleted`/`blocks_deleted` 只按第一遍计数（见 7.2、8.8）；
- 挂载点中该文件消失（`Get-ChildItem`/目录枚举不再出现）；Copy-Item 报
  `OperationCanceledException`；`status` 中该文件进入历史 `cancelled`（或不再出现）；
- `chunks-v2` 下无该 ino 的对象（非合并切片直删）；**合并对象**（`chunks-coalesced-v1`）不直接
  删除，计入 `coalesced_skipped` 由 GC/compaction 处理；
- Redis 无该 ino 的 chunk 列表/版本 key（`c{ino}_{idx}`、`:v`）；`u{slice}` / `uc_pending_idx` /
  `uc_orphan_idx` 无残留；`delslices` 空、coalesce ledger 空、node 不存在；
- 本地 `cache.root/dirty` 无该 ino 记录；
- 重启挂载/服务后该文件**不复活**；
- 其他文件哈希不变；无 close/flush 死锁；无悬挂 multipart upload；
- 打开句柄场景：取消后该 ino 的 WinFsp `write` 返回 `ERROR_OPERATION_ABORTED`（对应
  `STATUS_CANCELLED`），`flush` 不阻塞，句柄关闭后状态清理；
- 幂等/已完成/不存在语义与 rc 见 7.3（实测：重复取消 rc=0；已完成 `already_completed=true` rc=0；
  不存在 `not_found` rc=1）。

### 8.3 P2：已提交前缀 / `CommitBeforeUpload` 与合并对象

- **P2 状态**：合并对象按「跳过 + GC」已实现；`commit_before_upload` 下的跨客户端可见性/缓存
  语义**待完善**（其他客户端可能短时读到已删数据或 MISS）；下列为完整验收目标。
- 在 `commit_before_upload` 模式（或已产生已提交前缀的默认模式）下取消：验证元数据被删除、
  已上传对象被删除（或进入 GC）；其他客户端已读取的数据/缓存行为符合文档（TTL 内可能读到旧
  属性/旧数据，无事件失效）。
- 合并对象安全：构造两个 ino 共享同一 coalesced 对象组（现有 `write_coalesced` 路径），取消
  其中一个：另一个文件仍可读且哈希不变；共享组不被误删；仅当唯一成员时才删除（当前由 GC/ledger
  处理，`coalesced_skipped` 计数）。
- 崩溃恢复：在取消各阶段杀进程/重启，验证清理收敛、不复活、不误删其他文件。
- 跨客户端语义：记录「取消后其他客户端何时看到消失」（TTL/open-file cache/重启），并在文档中
  明确；不声称即时全局可见。

### 8.4 取消后检查命令（示例）

```bash
# 远端窗口 / PUT 统计（工作区脚本，通过 WSL 运行）
python3 /mnt/c/.../upload-burst-window.py <bucket> <HH:MM>

# Redis 残留检查（测试栈端口 16379、DB 号按卷）
redis-cli -p 16379 -n <DB> --scan | grep -E '^(u[0-9]+|uc_pending_idx|uc_orphan_idx)$'

# 名字空间一致性审计（工作区脚本）
bash /mnt/c/.../wsl-audit-names.sh

# 本地暂存目录检查：cache.root/dirty 下不得有目标 ino 的记录
```

### 8.5 常见问题排查

| 现象 | 可能原因 / 处理 |
|---|---|
| 挂载日志没有 `upload monitor ready ...` | 控制面启动失败；日志会有 `upload control channel unavailable: ...` 警告，挂载本身仍可用但无法查询；看该错误并重启挂载 |
| `no running brewfs-winfsp instance found (records: ...)` | 没有存活挂载进程；或记录目录 `%LOCALAPPDATA%\\brewfs\\winfsp` 无权限/被清理；确认挂载进程存活后重试 |
| `multiple brewfs-winfsp instances are running` | 同机多个挂载；用 `--pid` 或 `--mount` 指定 |
| `os error 233` / 偶发单次 `status` 失败 / 管道连接失败 | **旧构建的 233 竞态**：服务端写完响应后 `DisconnectNamedPipe` 丢弃未读缓冲；已在当前实现修复（写完等客户端读/关，最多 2 s；见 3.3、8.7）。旧数据：110 次 1 次；修复后 service 20/20 成功。若新构建仍出现，确认使用最新 exe、挂载进程是否正在退出，并检查 `%LOCALAPPDATA%\\brewfs\\winfsp\\service.err.log` |
| `control error [not_found]` | 取消目标 ino/path 不在当前 monitor 跟踪表/历史/路径登记表（`no upload matches the requested inode/path`，rc=1）；已完成文件若不在当前 monitor 历史（进程重启或历史淘汰）也返回 `not_found` |
| `control error [cancel_failed]` | 取消清理失败；可重试；结合挂载日志与 7.2 排查 |
| 取消后 `chunks-v2` 仍有遗留对象 | 旧构建的迟到 PUT 竞态（abort future 不能撤回已发 PUT）；当前实现已用两遍删除修复（7.2、8.8）；确认 exe 为最新，并检查该 ino 是否有在途块 |
| `meta_health=unreachable (...)` | 元数据后端探测失败（`meta_error`）；检查 Redis/PG 等连接与超时 |
| `--watch` 中途报错 | 实例在运行期间退出/控制面短暂不可用；watch 会打印错误并继续轮询（不退出）；实例恢复后自动继续，或重新执行 `status` |
| 进度不增长但 `state=writing` | 文件仍被写句柄打开；看 `uploaded_bytes`/`pending_upload_bytes`，等关闭句柄后再看是否 `done` |

### 8.6 P0 实测记录（2026-12-15，供参考）

环境：单客户端桌面目录挂载（PID **9816**，`C:\Users\Lenovo\Desktop\BrewFS-Test`）→ nginx 9002 →
RustFS 1.0.7；卷 `brewfs-manual-20261215-1322`、Redis DB8；`status --json` 约每 80 ms 轮询。

**批次 `p0run-2`**：100 个小文件（51,560,355 B）+ 1 个 1 GiB 文件（1,073,741,824 B）。

- 客户端可见：小文件 **0.429 s**；整体 **1.578 s**（15:12:09.980 → 15:12:11.562）。
- nginx：该窗口 **357 PUT**（100 + 257）全部 200；RustFS 对象 **703 个 / 1,125,520,877 B**；
  对象 mtime 窗口 **15:12:09.998 → 15:12:12.476**（**2.478 s**）。
- 监控：`all_done_at_ms` = `last_completed_at_ms` = `last_upload_done_at_ms` = **15:12:12.509**，
  比远端最后对象 mtime 晚 **+33 ms**（验收 ≤1 s ✓）；`large1g.bin` 进度单调：
  `0.6723 → 0.8239 → 0.9375 → done`；100 小文件 100/100 `done`；峰值 `pending=6`、
  `active=101`；`confirmed_bytes == total_bytes`（跨 p0run-2/3 两次共 **2,250,604,358 B**）；
  `completed_total=202`（2 批 × 101）。
- 另一批 `p0run-3` 远端对象窗口 15:13:06.755 → 15:13:09.316（2.561 s），同样 357 PUT。
- 注意：完成后 `recent_finished` 中文件的 `uploaded_bytes`/`written_bytes`/`slices` 可能为 0，
  进度来自 `committed_size`/`confirmed_bytes`（见 4.2「完成后字段变化」），属正常现象。

> 该结果为 2026-12-15 15:12 的联调实测；控制通道修复后的 service 验证见 8.7，P1 取消最终实测见 8.8。

### 8.7 控制管道 233 根因与修复验证（2026-12-15）

- **根因**：旧实现在写完响应后调用 `NamedPipeServer::disconnect()`（`DisconnectNamedPipe`），
  该 API 会丢弃管道缓冲区里尚未被客户端读走的数据；客户端稍晚读取即得到
  `ERROR_PIPE_NOT_CONNECTED (os error 233)`。此前 manual mount 的 1/110 瞬时失败、PID 3772 的
  6/6 失败、service 首测 `status` 失败，都是这个竞态，**不是启动慢**。
- **修复**（`src/winfsp/control/server.rs`）：写完响应后不调用 disconnect；最多等待 2 s 让客户端
  读完后关闭句柄（读取 1 字节），再 drop 该管道实例；accept 循环仍预先创建下一个实例。临时
  `[brewfs-winfsp][control] ...` 调试日志已删除（只保留 `upload monitor ready` 等服务日志）。
- **验证**：service 实例（PID 18852，Session 0）`status --pid` **20/20** 成功（0 失败）；
  `status --json`、`--pid`/`--mount` 发现均正常；watch 遇错继续逻辑不变。
- **历史对照**：旧构建曾出现 110 次轮询 1 次瞬时失败、另一轮 250/250 成功；修复后未再出现。

### 8.8 P1 取消实测（2026-12-15）

**旧构建竞态（p1run-2，delay 0，ino 3550）**：abort upload future 不能撤回已发出的 PUT；迟到 PUT
在第一遍 DELETE 中间/之后落盘。nginx 顺序：`DELETE 3667/0` → `PUT 3667/1..7、3668/0..1` →
`PUT 3667/0` → `DELETE 3667/1..7...`；审计发现残留 `chunks-v2/3667/0`。修复见 7.2（检测在途块
→ 等 500 ms → 第二遍幂等删除；计数只按第一遍）。

**修复后 p1run-3**（service 挂载、测试卷、ino 105、1 GiB、delay 0、progress 0.03125；取消发起
15:55:10.118）：

- `cancel` 返回 `accepted=true, state=cancelled`：
  `slices_deleted=7 blocks_deleted=56 committed_chunks=16 coalesced_skipped=0
  metadata_removed=true unlink=ok tasks_idle=true`；
- Copy-Item 报 `OperationCanceledException`，目标文件不存在；挂载点目录名无 `large1g.bin`；
- nginx 该窗口 PUT：slice ids = `[102,103,104,105,106]`，共 **39 PUT**；DELETE 共 **80**（两遍
  各 40：15:55:10 首遍、15:55:11 二遍）；
- 审计：`put_slices_still_present=[]`、`node_i105` 不存在、chunk keys 空、uncommitted keys 空、
  `uc_pending`/`uc_orphan=0`、`delslices=0`、coalesce ledger 空；
- 重启持久性：service 停止→重启后 `/p1run-3/large1g.bin` 不存在（不复活）；`svcrun-1` 100 文件
  0 哈希不一致；`done-test/small-001.bin` 哈希一致；
- 取消语义：进行中/重复取消/已完成/不存在分别见 7.3（`accepted`/`already_completed`/`not_found`
  与 rc 已实测；`cancel --path '/done-test/small-001.bin'` 与 `--ino 107` 返回
  `already_completed=true` 且 rc=0；`cancel --ino 999999` 返回 `not_found` 且 rc=1）；
- 取消延迟：存在在途切片时两遍删除额外约 0.5 s 窗口 + 第二遍 DELETE；p1run-3 从发起取消到响应
  在秒级（日志首遍 15:55:10、二遍 15:55:11）。

**p1run-1**（delay 120 ms，ino 3548，DB8）：`slices_deleted=16 blocks_deleted=128
committed_chunks=16`，审计全清，其他文件哈希一致。

> **P2（`commit_before_upload` 跨客户端可见性/缓存语义）仍未实现，保持「待完善」**；合并对象
> 仍按「跳过 + GC」处理。monitor 的 `history`/`completed_total` 按进程生命周期重置（重启后
> `completed_total=0`）。

## 9. 实现落点与关键原语（当前工作树）

| 能力 | 代码位置（当前/设计） | 说明 |
|---|---|---|
| 上传快照 | `src/vfs/io/writer/upload_status.rs`、`writer.rs`（`upload_snapshots`/`upload_snapshot`） | 只读遍历；`FileUploadSnapshot`、`UploadState`、`UploadSliceCounts`；含已提交/未提交拆分 |
| 移除事件 | `src/vfs/io/upload_events.rs`、`writer.rs`（`set_upload_event_sink`、`discard`、周期清理） | `WriterRemovedEvent`、`UploadEventSink`、`UploadCancelOutcome`/`UploadCancelState` |
| 监控器/采样/历史 | `src/winfsp/monitor.rs`（`UploadMonitor`、`PathRegistry`、`build_summary`） | 100 ms 采样、60 s 汇总窗口、512 条/600 s 历史、meta 探测、缓存扫描、`handle_cancel` |
| 控制协议 | `src/winfsp/control/protocol.rs` | 命名管道帧、请求/响应 JSON、字段与限额 |
| 控制服务/客户端 | `src/winfsp/control/server.rs`、`client.rs` | 命名管道服务端/客户端；超时、重试、错误映射；每连接一个请求-响应；写完响应等待客户端读/关（最多 2 s，不调用 `disconnect()`） |
| 实例发现 | `src/winfsp/control/registry.rs` | `%LOCALAPPDATA%\brewfs\winfsp\<pid>.json`、PID 存活、`--pid`/`--mount` 选择 |
| CLI | `src/winfsp/control/cli.rs`、`src/bin/brewfs-winfsp.rs` | `status`/`cancel` 子命令、人类可读与 JSON 输出 |
| 挂载集成 | `src/winfsp/mod.rs`、`src/winfsp/setup.rs`、`src/winfsp/service.rs`、`src/fs.rs`、`src/vfs/fs/mod.rs` | `MountedWinFs`/`MountedVolume` 生命周期（`mount` 与 `service` 共用 `start_mount`）、monitor/控制面、路径登记、`MountRuntimeInfo`、取消入口与 `STATUS_CANCELLED` 映射 |
| 取消清理（P1 已实现并验收） | `src/vfs/fs/mod.rs`（`VFS::cancel_upload`、`cancelled_uploads` fence） | `begin_cancel` → `wait_cancel_idle(5s)` → `cancel_slices` → unlink → `forget_writeback_for_inode`/`discard` → **两遍**删对象（`had_inflight` 时等 500 ms 再删）→ `remove_inode_chunks`/`remove_file_metadata` |
| 写回/取消状态原语 | `src/vfs/io/writer.rs`（`Shared::cancel`、`begin_cancel`、`cancel_slices`、`wait_cancel_idle`、`WriterTaskGuard`、`DataWriter::forget_writeback_for_inode`） | `cancel_requested`/`publication_freezing`；`data_epoch` + `frozen_epoch`；`try_commit` 取消跳过；任务计数/`Notify` |
| 暂存删除 | `src/vfs/cache/write_back.rs`（`FsWriteBackCache::remove_for_inode`） | 取消时删除 `cache.root/dirty` 中该 ino 的记录（`clear()` 不够） |
| 元数据删除 | `src/fs.rs`（`unlink`）、`src/meta/layer.rs`/`store.rs`/`client/mod.rs`、`src/meta/stores/redis/mod.rs`（`remove_inode_chunks`） | 删除 chunk 列表/版本 key、node、`delslices`、xattr；未提交切片行/孤儿索引由既有清理/GC 兜底 |
| 对象删除/合并 | `src/chunk/store.rs`（`delete_range`、`delete_coalesced_group`）、`src/chunk/store/coalesce.rs` | 非合并切片直删；有在途块时两遍删除（覆盖迟到 PUT，计数按第一遍）；共享合并对象跳过并计入 `coalesced_skipped` |
| multipart 清理 | `src/cadapter/s3.rs`（`MultipartCleanupGuard`） | drop 时 `AbortMultipartUpload`；上传 future 中止时触发 |

> 上表是当前工作树与 handoff 第 6.2/6.3 节的映射；最终模块路径/符号名可能随合并调整。
> 实现时必须保持：快照只读、取消幂等、不误删共享对象、不复活、不阻塞 close/flush。

## 10. 限制与未决点

以下为截至 2026-12-15 最终版的剩余未决/后续项（已解决的 233 竞态、两遍删除、
watch 遇错继续、P1 取消验收见正文与 8.7/8.8）：

1. **P2 跨客户端语义**：`commit_before_upload` 取消后其他客户端已读/已缓存数据的可见性、
   TTL/open-file cache 行为、读缓存失效；是否需要第三种「仅停止上传、保留已提交前缀」模式。
2. **合并对象 GC**：`coalesced_skipped` 的 `chunks-coalesced-v1` 共享对象如何由 GC/compaction
   证明全部成员退休并回收；验收时是否需要等待 GC 收敛及最长时限。
3. **取消边界与错误语义**：`STATUS_CANCELLED`/`ERROR_OPERATION_ABORTED` 在 WinFsp 各回调
   （write/flush/cleanup/close）的最终行为；打开句柄期间取消的边界（已验证新写入被拒、flush 成功，
   但"持有打开句柄时取消"的完整端到端用例可再补）；`cancel_failed` 与部分失败（warnings）的判定；
   `CommitBeforeUpload` 下的取消边界。
4. **崩溃残留**：当前无独立取消日志；取消中途崩溃时残留 `u{slice}`/`uc_*` 与合并对象的 GC/compaction
   收敛时限；是否需要取消日志以缩短收敛窗口。
5. **watch 行为**：遇错打印并继续轮询已实现；`--watch --json` 每行一个 JSON（NDJSON）；
   实例退出后是否重新发现实例仍开放。
6. **字段/窗口定稿**：当前字段名、`window_ms=60 s`、历史 512 条/600 s、`recent_finished` 20 条、
   采样 100 ms、`all_done_at_ms` 仅取最近 Done 等是否保持；若调整，需同步更新本文与验收。
7. **服务模式集成**：`brewfs-winfsp service` 已落地并实测（`register-service.ps1` 默认 `RunAs=.` +
   当前用户 Startup 文件夹自启 + 目录挂载 + `Recovery=1`；Task Scheduler 启动会 0xD0000022，未采用；
   盘符挂载在 service 子进程不可用）；多用户方案与剩余边界见 [winfsp-service.md](winfsp-service.md)。
8. **控制通道安全/边界**：233 竞态已修复（3.3/8.7）；仍开放：命名管道 ACL（当前仅本地、
   `reject_remote_clients(true)`；是否限制仅当前用户可连接）、多用户同机隔离、并发请求与 64 连接
   上限、响应过大场景。
9. **后端健康探测**：当前只探测元数据后端（5 s/2 s 超时）；是否增加 S3/数据后端探测、
   `cache_bytes` 扫描上限/频率调整。
10. **Web UI/SSE 与跨挂载聚合**：是否纳入本期；`GET /api/uploads`、`GET /api/events`、
    `POST /api/uploads/{ino}/cancel` 的最终形态；P3 跨客户端/跨挂载聚合；是否暴露 `.stats`
    虚拟文件。
11. **验收阈值**：P1 默认模式已实测（8.8）；P2 的跨客户端可见性与 GC 兜底时间待补；状态时间戳
   与远端窗口误差按 ≤1 s 验收（8.6 实测 +33 ms）。

## 11. 相关文档

- [winfsp.md](winfsp.md)：WinFsp 架构、功能、性能与已知限制（含 5.3 单客户端远端窗口数据）。
- [winfsp-handoff.md](winfsp-handoff.md)：交接总览、环境、历史测试结果与已知问题。
- [winfsp-upload-scaling.md](winfsp-upload-scaling.md)：上传扩展、瓶颈、缓存失效与第 11 节
  单客户端结论修正（远端窗口测量方法）。
- [winfsp-concurrency.md](winfsp-concurrency.md)：多客户端并发读写与 RBAC 组合。
- [central-cache.md](central-cache.md)：中央 S3 读缓存与缓存失效。
- [winfsp-service.md](winfsp-service.md)：常驻服务（`service` 子命令、Launcher 注册、自启、
  崩溃恢复、状态查询）。
