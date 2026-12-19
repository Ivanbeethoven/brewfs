# BrewFS Windows 原生挂载（WinFsp）实现报告

首次安装、日常使用和故障处理请先阅读 [Windows 客户端使用与运维指南](windows-client.md)。下文保留历史测试配置和测量结果。

> 分支：`feature/winfsp`（**未合并到 main**，仅本地/实验分支）
> 版本基线：`b5ca6bd`
> 日期：2026-12-14
> 2026-12-15 更新：补充 5.3 单客户端远端上传完成窗口复测（修正「服务端约 100 MB/s 上限」的旧结论），并交叉引用上传监控/异步取消与常驻服务文档。
> 普通删除的文件默认永久保留。按需配置自动过期、恢复与旧记录迁移见[回收站与自动回收](trash-gc.md)。

在一次性测试卷上可运行 `deploy/winfsp/test-file-operations.ps1 -Root Z:\`，验证
7 组 `SetLength`、重开读取、子目录和文件的 `Get-Acl`。开启大小写兼容时再加
`-CheckCaseAliases`。脚本创建独立临时目录，退出时删除自己的测试文件和空目录，
测试文件会遵循卷的回收站策略。脚本也会检查文件和目录的隐藏、系统属性，以及跨 EOF 写入后空洞读零。

上传最终失败时，参见[离线重建步骤](winfsp-upload-monitor.md#22-用-recover-离线重建文件)。
`brewfs-winfsp recover` 只重建到新文件，保留所有原始副本。

### 文件占用与桌面通知

在交互式 Windows 桌面执行 `brewfs-winfsp.exe mount` 后，挂载成功时自动显示原生托盘图标。
卸载会同时移除图标。只需客户端 EXE 和已安装的 WinFsp 运行时，无须运行 PowerShell。
双击图标或点击通知打开文件列表，选中文件可复制路径或打开所在目录。右键可暂停提醒或退出托盘。
关闭列表只会收起窗口。退出托盘或托盘启动失败均不影响挂载与写锁。

在挂载前设置环境变量 `BREWFS_WINFSP_TRAY=0` 可关闭自动托盘。若曾单独运行
旧版 `brewfs-tray.ps1`，升级时请从旧图标菜单退出，避免重复提醒。
没有交互桌面的服务无法在会话 0 显示图标。新版注册脚本在登录启动项中使用同一个 EXE 的
`tray --mount X:` 模式连接服务，要求当前用户可读取实例记录并访问本机控制管道。
已有服务部署需要更新原登录启动项。该模式等待挂载最多 45 秒，挂载结束时退出。
不会将服务身份切换为登录用户。

**本地演示**　解压 Windows 工作流测试包后，双击与 EXE 同目录的 `demo-tray.cmd`。
演示只使用虚构数据，不挂载磁盘、不访问 Redis 或 S3。每六秒切换一种提醒。
窗口内可以暂停、前后切换和重放。若 Windows 的“请勿打扰”隐藏系统气泡，窗口内仍会显示相同的提醒文字。

```text
brewfs-winfsp.exe tray --demo
brewfs-winfsp.exe tray --self-test
brewfs-winfsp.exe locks --mount X:
brewfs-winfsp.exe locks --mount X: --json --watch
```

应用需要自行选择只读重试。收到释放提醒后先保留本地草稿，再重新打开最新版本。
释放只是一次观察，其他客户端仍可能再次抢先获得写锁。

- `mine` 表示本挂载持有写锁，时间从本机取得写锁开始计算。
  `blocked` 表示本挂载的写入尝试遇到冲突，时间从首次冲突开始计算，无法确定对方最初的打开时间。
  `unknown` 表示查询失败。仅确认该 inode 已无 flock 时报告 `released`。
- 默认用 Redis 会话中的主机名和 PID 标识占用端。若需要在团队中展示昵称，挂载前可设置
  `$env:BREWFS_WINFSP_LOCK_LABEL = '小林'`。显示名只作提示，不参与权限判断。
  仅显式设置时通过 `winfsp:label:<session-id>` 发布，4 分钟刷新一次，10 分钟过期。
  不自动发布 Windows 用户名或文件路径。缺少显示信息时仍保留冲突提示。
- 交互式挂载的托盘在进程内读取快照。列表隐藏且没有待确认的冲突时，监控任务等待新事件。
  正常打开成功、读取和写入均不会唤醒该任务或为其增加 Redis 请求。仅打开列表或跟踪冲突期间
  每两秒刷新一次，按 inode 批量查询冲突，不扫描共享盘。服务桌面伴随模式每两秒查询本机管道。
  最多显示 128 个本机写锁和 64 个本机冲突，冲突最多跟踪 24 小时，已释放记录保留 60 秒。
  列表不代表全卷的编辑状态。
- 在两个空闲的独立测试挂载上执行 `deploy/winfsp/test-lock-tray.ps1 -Root X:\ -PeerRoot Y:\`
  可以用真实事件验证提醒序列。该测试创建并删除一个随机命名的文件。

### Windows 验收

请使用专用测试卷。下面的示例假定两个挂载指向同一个 Redis 命名空间和对象前缀，
分别使用独立的本地缓存目录。启动挂载进程前设置 `BREWFS_WINFSP_NAMED_STREAMS=1`。
只测一个挂载时可省略 `-PeerRoot`，未开启命名流时省略 `-CheckStreams`。

```powershell
.\deploy\winfsp\test-file-operations.ps1 -Root Z:\ -PeerRoot Y:\ -VisibilityTimeoutMs 2000 -CheckStreams -CheckConcurrentWrites
```

`-CheckConcurrentWrites` 使用 40 个独立句柄并发写入 8 KiB 区间，再重开核对全部字节。
`-PeerRoot` 预热对端目录后，连续检查 10 个新文件的创建和删除延迟。每次文件名可见后只读一次，
首次读取就必须得到完整的 `peer`。脚本还会保留一个打开的空文件句柄，等待对端写入后将文件截断至
4096 字节再扩至 17080 字节，检查保留的前缀和新增的零字节。交换盘符重复执行可检查反方向。
超时是测试阈值，各层缓存独立计时。必要时对照两端进程启动时间、挂载日志中的内核缓存配置、
`brewfs-winfsp status --json` 和客户端 TTL。

普通文件的写句柄在 WinFsp Cleanup 时提交脏数据快照，最多等待该任务 250 毫秒。
超时后上传继续，客户端在后台等待任务结束再释放句柄。这个上限只针对 Cleanup 的上传等待，
不包括数据写入、显式 Flush、删除或其他文件系统操作。正常关闭不能证明远端已提交。
存储不可用时，从写入端读回并保留源文件，按[故障处理步骤](winfsp-upload-monitor.md#21-上传失败时找回未提交数据)
检查上传状态。需要确认写回结果的程序应显式调用 `FlushFileBuffers` 或 `FileStream.Flush(true)`。

共享挂载发现缓存中的普通文件长度为零时重新查询后端，空文件密集的负载会增加元数据请求。
创建者尚未写入或提交时，对端仍可能看到空文件。跨机发布完整内容时可先写临时文件，
显式刷新并检查结果，再原子改名。截断使用 Redis 中当前的文件长度计算裁剪范围。

**升级共享卷时，请更新所有写客户端**。旧客户端刷新时间戳时会一并提交本地文件长度，
可能覆盖另一个客户端已提交的更长文件。Redis 新客户端由切片提交原子扩展长度，
随后仅刷新时间戳。Redis 修改 inode 属性时会比较原记录，并发冲突时重读重试，最多尝试 32 次。
显式截断仍按指定大小执行。针对不重叠区间的写入测试不涵盖多客户端同时截断、追加或写同一字节。

### 共享卷升级与回退

本版本采用以下兼容策略。部署到共享卷前记录所有写入端的版本、卷名、缓存目录和配置。

| 项目 | 默认值与使用条件 |
|---|---|
| 文件名 | 保留大小写和原始 Unicode 序列。默认区分大小写，避免合并已有同名项。纯 Windows 卷先排查大小写冲突，再按需统一启用大小写兼容。 |
| 属性缓存 | WinFsp 默认 5000 毫秒。需要快速感知跨客户端变化的 Redis 共享卷可统一设为 500 毫秒，监测 Redis 请求量和时延。 |
| 命名流 | 默认关闭。启用后每个普通文件最多 16 个命名流，合计 65536 字节。 |
| 回收站 | 默认永久保留，旧记录不自动清理，扫描周期默认 600 秒。启用期限前核对最老删除时间和存储用量，先在副本演练恢复。 |
| 稀疏文件与链接 | 支持越过 EOF 写入、空洞读零和按已分配块报告占用。WinFsp 2.1 不支持显式设置稀疏标志。Redis 卷支持相对符号链接，限制见下文。 |
| 权限 | Redis 挂载支持文件和目录的 Windows DACL 及创建时继承。修改需具备 Windows 写 DACL 权限、挂载写入能力和 BrewFS 属主权限。 |

部署前由运维提供并逐机验证实际后端、卷和凭据，禁止使用示例配置连接生产环境。
建议按机器签发可单独吊销的 S3 凭据，权限限定到指定卷。Redis 也按部署单元限制账号权限和网络范围。
不要在通用客户端包中分发共用密钥。部署工具负责向目标进程注入凭据，当前注册脚本的 AWS 参数
会写入用户环境，不能当作加密存储。未配置实际桶、DB 和授权时应停止上线，不要改为匿名访问。
WinFsp 作为独立安装的系统依赖，测试包仅含客户端。发布方需另行核实授权，未确认前不随其他产品分发驱动或安装包。

1. 先让所有写入端停止新写，逐个挂载检查 `status --json` 的待上传字节、活动任务和失败记录。
   处理失败副本后，备份 Redis、对象存储和客户端恢复副本。在隔离卷演练恢复，核对 SHA-256、
   命名流和隐藏/系统属性。仅复制默认数据流无法保留扩展属性。
2. 更新所有写入端，再统一回收站策略和命名流开关。需要永久保留时移除所有客户端的显式期限。
   保持旧记录保护开启。命名流默认关闭，只在所有写入端都支持 Redis 扩展属性原子更新、
   且备份已验证后开启。旧客户端未升级前停止其写入。
3. 用两个独立缓存目录运行上面的双向测试，检查写入、截断、恢复和上传队列后再恢复正常写入。
   回退前同样先停止写入并备份，避免只回退一个写入端。若需读取新格式的属性或命名流，
   先在隔离副本验证旧版本。无法确认兼容性时保留新版读取路径。

### Redis 回归

Linux 下的隔离回归需要 Redis 7+ 可执行文件，进程使用临时 Unix socket。
`redis_report` 覆盖独立客户端、同文件并发写入、流与属性、恢复、EOF、大小写、上传阻塞和最终失败。
阻塞用例通过信号量暂停 1 MiB 和 4 MiB 的块写入，要求 Cleanup 在 1 秒内返回，
上传完成前能在原挂载读回，放行后从独立挂载逐字节校验。健康路径检查 10 次首次读取。
最后一项使用始终报错的块存储，写入 4 MiB 并检查 flush、close、Redis 大小及
`failed-uploads/*.ubc` 净荷哈希。不需要中断对象存储或代理。WinFsp 的 Close 和 Cleanup
回调没有错误返回值，应用需要调用 Flush 才能直接收到写回错误。恢复副本含明文，应限制缓存目录访问。

```sh
BREWFS_TEST_REDIS_BIN="$(command -v redis-server)" cargo test --lib redis_report -- --include-ignored --test-threads=1 --nocapture
BREWFS_TEST_REDIS_BIN="$(command -v redis-server)" cargo test --lib redis_trash_gc_restart -- --ignored --nocapture
```

### Windows 分发说明

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos

<https://github.com/winfsp/winfsp>

发布前核对 [WinFsp 2.1 许可证](https://github.com/winfsp/winfsp/blob/v2.1/License.txt)。
FLOSS 例外要求符合开放许可条件、在用户界面及面向用户的文档中保留署名和仓库链接，
并禁止与专有软件链接或一起分发。该例外允许分发未经修改的官方安装程序。
其他分发方式需由发布方确认相应授权。BrewFS 的帮助信息和本文档提供署名，不代表取得商业授权。

## 1. 架构结论

BrewFS 没有中心化的服务端进程。它的部署模型是：

```
Linux 服务器：  元数据后端（Redis / PostgreSQL / etcd / TiKV） + 对象存储（RustFS / MinIO / S3）
Windows 客户端： brewfs-winfsp.exe（WinFsp 适配器 + BrewFS 客户端栈）
Linux 客户端：   brewfs mount（FUSE 适配器 + 同一套 BrewFS 客户端栈）
```

因此"Windows 上只运行一个 adapter、BrewFS 主体在 Linux 服务器上"是成立的：

- Linux 服务器侧运行元数据后端与对象存储（以及可选的 Linux FUSE/网关客户端）；
- Windows 侧只运行 **`brewfs-winfsp.exe` 一个进程**，不运行任何 BrewFS 服务端；
- 多个 Windows 客户端可以同时挂载同一个卷，共享同一份 Redis/对象存储元数据与数据；
- 客户端与 Linux FUSE 走的是同一条数据路径（VFS → chunk → 对象存储，元数据走 Redis/S3），
  中间不经过 WebDAV HTTP 协议栈，这正是性能能逼近 Linux FUSE 的原因。

本次压测为与 Linux FUSE 基线对齐，对象存储用 Windows 本地盘（`local-fs`）、元数据用 WSL 中的 Redis
（跨网络访问 `redis://172.30.252.28:16379/0`）。生产部署改为
`--data-backend s3 --s3-endpoint http://<linux-server>:9000 ...`，对象数据就全部留在 Linux 服务器上。

## 2. 实现内容（全部在 `feature/winfsp` 分支）

### 2.1 Cargo feature（独立、增量）

- 新增 feature `winfsp = ["dep:winfsp"]`（依赖 `winfsp` crate 0.13.2，WinFsp 2.1）；
- 新增 feature `fuse`，`fuse-io-uring-runtime` / `fuse-tokio-runtime` 依赖它；`asyncfuse` 改为可选依赖；
- 新增 Windows 专用二进制 `brewfs-winfsp`（`src/bin/brewfs-winfsp.rs`，`required-features = ["winfsp"]`）；
- 原 `brewfs` 二进制增加 `required-features = ["fuse"]`；
- `build.rs` 在启用 `winfsp` 时发射 WinFsp 动态链接延迟加载参数
  （`rustc-link-lib=dylib=delayimp` + `/DELAYLOAD:winfsp-x64.dll`）。

启用方式（仅 Windows）：

```powershell
cargo build --release -p brewfs --bin brewfs-winfsp `
  --no-default-features --features winfsp
```

Linux 默认构建（`default = fuse-io-uring-runtime + gateway-s3 + gateway-webdav`）不受任何影响。

### 2.2 Windows 适配层：`src/winfsp/`

- `src/winfsp/mod.rs`：实现 `winfsp::filesystem::FileSystemContext`，把 WinFsp 回调映射到
  `crate::fs::FileSystem`（路径级 BrewFS API）：
  `get_security_by_name / open / create / cleanup / close / flush / get_file_info / read /
  write / set_file_size / set_basic_info / set_delete / rename / read_directory /
  get_volume_info / overwrite` 等；
- 卷参数保留原始文件名，默认区分大小写。可在启动挂载进程前设置
  `BREWFS_WINFSP_CASE_INSENSITIVE=1`，开启 ASCII 字母大小写兼容。已有精确拼写优先，
  找不到时查找同目录唯一匹配项。若存在多个候选，则拒绝有歧义的名称。
  该选项需要额外元数据查询，不能约束其他客户端并发创建大小写不同的名称。
  POSIX 客户端写入的卷建议保持默认值。
- Redis 挂载的目录项、inode 和路径缓存默认有效期为 100 毫秒，缩短其他挂载看到删除和改名的等待。
  `BREWFS_WINFSP_NAMESPACE_TTL_MS` 可单独设置正值。未设置时遵守显式的
  `BREWFS_META_CACHE_TTL_MS`，例如旧配置中的 5000 仍会保留 5 秒缓存。
  缓存到期和网络往返都会影响实际可见时间。较短的有效期会增加部分元数据查询。
  已打开文件的属性缓存默认仍为 5 秒，读写数据缓存不变。
- 使用 Redis 的 WinFsp 挂载默认启用 `BREWFS_WINFSP_SINGLE_WRITER=1`。首次可写打开会尝试获取
  该 inode 的 Redis 会话锁，另一个挂载仍可在权限允许时只读打开。写入、删除或替换被占用的文件会
  返回共享冲突。应用需要自行选择只读重试。一个挂载内的多个本地句柄仍按 Windows 共享规则处理，
  最后一个写句柄关闭并完成待处理上传后释放锁。挂载异常退出时要等待过期会话清理。
  可设为 0 关闭。所有写客户端需要同步升级并使用一致配置。
- 该协调只约束参与的 WinFsp 挂载，不能限制旧客户端、直接操作后端或未申请锁的其他入口。
  锁覆盖打开的写句柄，无法判断编辑器关闭句柄后保存在内存中的草稿版本。需要保证旧草稿不覆盖
  新内容的应用应使用保存版本校验，并在冲突时保留副本。断线、会话失效和多路径并发替换
  不提供跨客户端事务保证。可在两个独立测试挂载上运行
  `deploy/winfsp/test-peer-writers.ps1 -Root X:\ -PeerRoot Y:\` 验证。
- 后端支持扩展属性时，隐藏和系统标志随 inode 存在 `system.brewfs.winattrs` 中。
  Redis 目录枚举每 512 个 inode 批量查询。仅修改时间戳时保留现有标志。
- Redis 可选小型命名数据流，默认关闭。挂载前设置 `BREWFS_WINFSP_NAMED_STREAMS=1` 后，
  既有普通文件可使用 `file:stream` 或 `file:stream:$DATA`，例如 Zone.Identifier。
  名称按 ASCII 忽略大小写。每个文件最多 16 个流，原始内容合计上限 64 KiB，
  超限写入报错。数据和标识共同保存在 `system.brewfs.streams.v1` 中，修改时原子比较旧值，
  失败重试。旧句柄不能修改删除后同名重建的流。流随主文件改名及回收站恢复，单独删除流立即生效。
  目录流、单独改名流、独立流属性和大数据流不支持。所有读写端应使用一致配置。
  备份工具需要保留扩展属性。启用后会增加 Redis 内存用量和流读写开销。
  单次超限写入会失败，同一流句柄下次 Flush 会再次报告最近的写入错误。
  PowerShell `Set-Content -Stream` 可能把一次命令分成多次写入并忽略部分错误。
  之前成功的片段仍然存在。写之前检查编码后的实际字节数和所有流的总量，
  重要数据用普通文件，写完后通过独立句柄核对实际内容。不要依赖脚本的成功提示。
  Windows PowerShell 5.1 所用的 .NET Framework 可能拒绝带流名的路径，请在 PowerShell 7 中运行
  `./deploy/winfsp/write-stream.ps1 -LiteralPath Z:\sample.txt -Stream Note -Bytes ([Text.Encoding]::UTF8.GetBytes('note'))`。
  脚本在打开流前检查总量，使用单次写入和显式 Flush，再用独立句柄核对字节。
  同一流请使用单一写入端。写入、调整长度和回读是多个操作，执行失败后应保留原始数据并核对流。
  `-CheckStreams` 在 PowerShell 7 下会调用同目录的该脚本验证容量边界。
  Windows PowerShell 5.1 下只检查小流，不覆盖容量边界。
- 文件名保留原始 Unicode 序列，不进行 NFC/NFD 归一化。视觉相同的名称可能是不同文件。
  升级前应按原始名称核对重名条目，避免自动合并或覆盖。
- Redis 卷在 inode 的 `system.brewfs.windacl.v1` 扩展属性中持久化 DACL。
- 每个打开的句柄保存 `WinFile<S>`：路径、inode、`DirBuffer`、是否目录、
  `delete_on_close` 标志、以及一个真正的 BrewFS `File` 句柄（读写直接走它的 `read_at` /
  `write_at`，避免每次按路径重开）；
- `src/winfsp/setup.rs`：从与 `brewfs mount` 相同的 `MountConfig` 构建后端（SQLx/Redis/etcd/TiKV
  元数据，local-fs/S3 对象存储），构造 `VFS` 与 `FileSystem`，再交给 WinFsp 挂载；
- 挂载入口：`brewfs-winfsp mount Z: --data-backend local-fs --data-dir ... --meta-backend redis
  --meta-url redis://...`，支持 `--config <yaml>`；
- 2026-12-15 新增 `brewfs-winfsp status [--watch] [--json]`、`brewfs-winfsp cancel --ino/--path`
  子命令（上传监控与异步取消，见 `doc/operations/winfsp-upload-monitor.md`）；`service` 常驻服务
  子命令已落地并实测（`src/winfsp/service.rs`，WinFsp 服务类名 `brewfs`，启动前清理残留挂载点；
  Startup 自启、`Recovery=1`；当前注册实例 PID 28152）；注册/卸载脚本见
  `deploy/winfsp/register-service.ps1`、`unregister-service.ps1`；详见 `doc/operations/winfsp-service.md`。

### 2.3 Windows 编译支持（`#[cfg]` 平台适配，不改 Linux 行为）

为让核心库在 Windows 上编译，做了最小化平台适配：

| 文件 | 改动 |
|---|---|
| `src/lib.rs` | `fuse` 模块由 `fuse` feature 控制；`cli/console` 仅在 fuse 或 gateway feature 下编译；`winfsp` 模块仅在 `winfsp + windows` 下编译 |
| `src/control/mod.rs` + 新 `compat.rs` | Unix 域的 `client/runtime/server` 仅在 `cfg(unix)` 编译；Windows 提供 `InstanceRecord/RuntimeRegistry/ControlServer/ControlHandler` 空实现 |
| `src/meta/client/mod.rs` | control-plane 相关导入按平台选择真实实现 / 兼容桩 |
| `src/fs.rs` | uid/gid 在非 Unix 固定为 root；`FileSystem` 的 `MetaStore` 泛型放宽为 `?Sized`（可接受 `dyn MetaStore`），新增 `from_vfs` |
| `src/meta/file_lock.rs` | libc 锁常量改为与 Linux 值一致的字面常量（0/1/2） |
| `src/meta/mod.rs` + stores | `XATTR_CREATE/REPLACE` 改为平台无关常量（1/2） |
| `src/meta/layer.rs` | `reserve_inline_roots` 归入 `fuse` feature |
| `src/native_base/ingest/source.rs` | 非 Unix 下用 `Metadata` 的通用字段合成 mode/mtime/identity |
| `src/vfs/fs/mod.rs` | `FuseNotify` 在无 fuse feature 时用空实现；FUSE 读取消与 `asyncfuse::Errno` 方法归入 `fuse` feature；状态字段与构造器相应 cfg |
| `src/vfs/mod.rs` / `stats.rs` | `fuse_read_cancel` 模块与 `RequestObserver` 实现归入 `fuse` feature |
| `src/vfs/cache/write_back.rs` | `fallocate` 预分配仅在 Unix 执行 |
| `src/cadapter/localfs.rs` | Windows 用 `seek_read` 实现 `read_at` |

## 3. 构建环境说明

Windows 侧编译 `winfsp` crate 需要：

- **WinFsp 2.1 运行时**（已安装 `C:\Program Files (x86)\WinFsp`，服务 `WinFsp.Launcher`）；
- **protoc**（`etcd-client` 的 build script，已放在 `tools/protoc/bin`，设置 `PROTOC`）；
- **libclang**（`winfsp-sys` 的 bindgen 生成绑定，已用 `pip install --target tools/libclang libclang`，
  设置 `LIBCLANG_PATH=...\tools\libclang\clang\native`）；
- WinFsp SDK 头/库来自 `winfsp-sys` crate 自带副本（不依赖 `system` feature）。

挂载和服务模式优先使用客户端同目录的 WinFsp DLL。若没有随包 DLL，客户端会按当前
架构从 WinFsp 安装程序登记的 `InstallDir\bin` 加载运行库，无需修改系统 `PATH`。
离线 `recover` 不需要安装驱动。

## 4. 功能验证

挂载后通过 Windows 侧操作验证：

| 操作 | 结果 |
|---|---|
| 挂载 `Z:`（WinFsp） | ✅ 成功，根目录可列举 |
| 中文目录/文件名 `测试目录\子目录\hello.txt` | ✅ 创建 / 读写正常 |
| 8 MiB 随机数据写入后回读 | ✅ SHA-256 一致 |
| `Rename-Item` / 跨目录 `Move-Item` | ✅ 成功（修复了 WinFsp 大写目录名问题） |
| 递归删除 `Remove-Item -Recurse` | ✅ 成功 |
| 服务端落盘 | ✅ `D:\brewfs-winfsp-data` 出现对象文件，Redis 元数据正常 |

调试发现并修复：WinFsp 默认将新路径按大写规范化（`/DEMO/hello9.txt`），导致大小写敏感的 BrewFS
重命名返回 NotFound；将卷参数 `case_sensitive_search(true)` 后修复。

## 5. 端到端性能压测（同一数据集）

数据集：`D:\qy-unpacked\qy-steel-full-delivery-20261127`
17,683 文件 / 1,789.7 MB（1,876,687,108 字节），17,683 文件校验一致。

| 路径 | 耗时 | 吞吐 | 文件速率 | 相对 FUSE |
|---|---|---|---|---|
| Linux FUSE `cp -r`（基线） | 37.1 s | 49.6 MB/s | 476 文件/s | 1.00× |
| **Windows WinFsp 适配器（本次，开启元数据长 TTL）** | **62.2 s** | **28.8 MB/s** | **284 文件/s** | **1.68×** |
| Windows WinFsp + RustFS/nginx 中央缓存（2026-12-15 新测，最终二进制） | 67.3 s | 26.6 MB/s | 263 文件/s | 1.81× |
| Windows rclone mount（WebDAV） | 181.2 s | 9.9 MB/s | 98 文件/s | 4.88× |
| Windows rclone copy（WebDAV 直传） | 732.7 s | 2.4 MB/s | 24 文件/s | 19.75× |

结论：WinFsp 适配器路径比 WebDAV/WebClient 快约 **2.9×**（对比 rclone mount）到 **11.8×**（对比 rclone
copy），达到 Linux FUSE 约 **58%** 的吞吐（1.68× 耗时）。剩余差距主要来自 Windows 文件系统回调语义（每个文件
open/close、属性查询、robocopy 的 CreateFile/SetInformation 流程）以及每次回调到异步 VFS 的
`block_on` 调度开销；不再经过 HTTP/WebDAV 协议栈。

> 最终数据在修复 WinFsp 大目录枚举问题并开启 BrewFS 元数据长 TTL（5 s / open-file cache 30 s）
> 后重新测量，17,683 文件 / 1,876,687,108 字节逐字节一致。

### 5.1 管理员权限复测：RustFS、内核缓存、RBAC 与多客户端并发（2026-12-15）

- 管理员会话中 WinFsp 挂载正常，日志确认 `WinFsp kernel cache mode=full`：
  `FileInfoTimeout=5000ms`、`DirInfoTimeout=0ms`、`VolumeInfoTimeout=10000ms`、`SecurityTimeout=10000ms`。
- WinFsp + RustFS/nginx 单客户端复制完整数据集：最终二进制 67.3 s、26.6 MB/s、263 files/s
  （另一轮源页缓存较冷时为 89.9 s、19.9 MB/s、197 files/s），目标 17,683 文件 /
  1,876,687,108 字节一致；大目录 QY70 3,168 条完整列出。源文件页缓存冷热会造成明显波动，
  引用时需注明条件。
- 3 个独立 WinFsp 客户端并发写（完整数据集分片）：wall 30.64 s，聚合 58.4 MB/s，577 files/s，
  三个分片树哈希与源一致；4 个客户端并发读同一 5,894 文件 / 625.6 MB 目录：wall 33.61 s，
  聚合 71.0 MB/s，701 files/s，nginx 47,152 次 GET 中 75.0% HIT。
- 多用户角色端到端测试通过：viewer 不能创建/写/改名/删除；editor 可创建/写/改名但不能删除；
  maintainer 可全操作；与 POSIX 权限 AND 生效。未授权用户/错误 token 在挂载前失败。
- 复测中发现并修复：仅属性访问（`FILE_WRITE_ATTRIBUTES`）被误当成数据写打开，导致 robocopy
  在 0444 文件上改属性失败（Error 5）；修复后 robocopy / 并发写恢复正常。
- 目录缓存（`DirInfoTimeout≠0`）复测仍出现大目录截断（QY70 只列 385 / 总 9,465 条），默认保持 0；
  文件属性内核缓存已验证。

### 5.2 多用户并发上传扩展与缓存失效（2026-12-15）

- 8 个独立用户/独立盘符/独立缓存的 WinFsp 客户端，将完整 17,683 文件按字节分成 8 份，并发上传到同一
  新卷的不同目录；N=1/2/4/8 全部成功，8 个目标子树逐文件 SHA-256 与源一致。
- 聚合吞吐在约 4 个用户时饱和：23.8 → 42.9 → 63.8–67.5 → 63.9–64.1 MB/s；N=8 时单用户约
  8 MB/s（N=4 时约 16–18 MB/s）。可支持至少 8 个并发上传用户；若要求每用户接近单用户速度，
  则约 1–2 个，要求 16–18 MB/s 则约 4 个。
- 瓶颈不在 CPU（host 约 50%，WSL 约 14.6%）、nginx（约 0.17 核）、Redis（约 0.28 核）或网络
  （Windows↔WSL 原始 TCP 约 1.25 GiB/s）；磁盘 busy-time 高、iowait 升高，且 4 KiB 同步写仅约
  1,047 IOPS，主要瓶颈为服务端 RustFS 的磁盘小写/同步 I/O 路径。
- 缓存失效策略按新 bucket + 独立 `cache.root` 设置并验证：上传期间只有 PUT；全新缓存首次读取
  新文件为 MISS、另一客户端再读为 HIT；两个 bucket 写入同一 key 不串缓存。详见
  `doc/operations/winfsp-upload-scaling.md`。
- 大文件对照（8 个客户端各 1 GiB 随机文件，共 8 GiB）：客户端可见 robocopy 仅 7.57 s，但远程
  PUT 持续 86.04 s（1,709 个 PUT 发生在客户端返回之后），**该 8 客户端争用 + 排空场景**的
  端到端 durable 聚合吞吐约 **95.2 MB/s**。客户端可见的大文件吞吐主要来自热页缓存与写回缓冲，
  不能作为持久容量依据；95.2 MB/s 也不能写成单客户端或服务端固定上限（单客户端 1 GiB 实测
  见 5.3）。2,060 次 PUT / 0 次 GET，上传不经过读缓存。
- 直连 RustFS（绕过 nginx）小文件 N=8（源文件页缓存已热）：26.78 s / 66.8 MB/s，与经 nginx 的
  27.92–28.01 s / 63.9–64.1 MB/s 基本一致。上传路径不需要中央读缓存；读多客户端共享冷数据时
  nginx 缓存仍有价值。小文件写入瓶颈集中在多客户端并发场景；单客户端 1 GiB 远端 PUT 完成
  窗口实测 2.059 s（≈521.5 MB/s，见 5.3），不存在「服务端约 100 MB/s 上限」。

### 5.3 单客户端远端上传完成窗口复测（2026-12-15）

针对「服务端约 100 MB/s 上限」的旧表述，在单客户端上以 nginx 9002 → RustFS 1.0.7 复测远端
PUT 真正完成的窗口。远端窗口取 nginx access log 的 PUT 时间与 RustFS 对象落盘 `mtime`
（`upload-burst-window.py`），并等待 PUT 流静默；客户端可见的复制返回不等于远端完成。

| 场景（单客户端） | 客户端可见 | 远端 PUT 完成窗口（对象 mtime） | PUT / 对象 / 对象字节 | 远端吞吐 |
|---|---|---:|---:|---:|
| 1 GiB 单文件 | 复制返回早于远端窗口结束（未记录精确值） | 13:24:01.094 → 13:24:03.153（**2.059 s**） | 257 / 514 / 1,073,907,975 B | **≈521.5 MB/s** |
| 99 个小文件（首次手动复制） | — | 13:40:22.966 → 13:40:23.608（**0.642 s**） | 99 / 188 / 51,537,358 B | ≈80.3 MB/s |
| 100 个小文件整批（`batch2`） | 0.523 s | 14:19:23.426 → 14:19:23.769（**0.343 s**） | 100 / 189 / 51,612,902 B | ≈150.5 MB/s |

- **条件**：单客户端（桌面目录挂载）→ nginx 9002 → RustFS 1.0.7；上传窗口内为 PUT，不经过 nginx
  读缓存（读回/校验在窗口之外）；源文件位于本机盘，页缓存冷热未单独控制（`batch2` 前源文件
  已被多次读取；1 GiB 源未记录）。`upload-burst-window.py` 的 MB/s 按 `10^6 B/MB` 计；换算为
  MiB/s 后 1 GiB ≈ 497 MiB/s、100 小文件 ≈ 143.5 MiB/s，结论不变。
- **正确性**：1 GiB 副本回读 5.95 s，SHA-256
  `E0E0C7CE934241D028438B51E27C8FFC1802FD76CE21F671935ADE8F58C7BDF7` 与源一致；`batch2`
  100/100 文件哈希一致。
- **结论**：单客户端不存在「服务端 ~100 MB/s 上限」；~95.2 MB/s 只是 8 客户端 × 1 GiB 并发
  争用 + 排空场景的聚合 durable 吞吐（见 5.2）。首次手动复制 100 个小文件只落地 99 个
  （`small-001.bin` 未创建，nginx 也只有 99 个 PUT）；单独补拷成功（客户端可见 0.012 s，远端
  单对象落盘 14:08:25.114，1 PUT / 1 对象 / 75,544 B），属已记录的偶发复制丢文件现象，与吞吐
  结论相互独立。
- **数据来源**：2026-12-15 本机实测；完整条件、脚本与口径说明见
  `doc/operations/winfsp-upload-scaling.md` 第 11 节。

并发测试细节见 `doc/operations/winfsp-concurrency.md`；上传扩展与缓存失效见
`doc/operations/winfsp-upload-scaling.md`；缓存与 RustFS 测试见 `doc/operations/central-cache.md`；
上传监控与异步取消见 `doc/operations/winfsp-upload-monitor.md`；常驻服务见
`doc/operations/winfsp-service.md`；交接总览见 `doc/operations/winfsp-handoff.md`。

## 6. 已知限制 / 后续改进

- 只支持 `volume_format=flat`；workspace/packed 卷暂未在 Windows 暴露；
- 目录枚举对每个子项执行一次 `lstat` 以填充 WinFsp `FileInfo`（保证大小/时间正确），
  超大目录首屏会慢一些（可后续用 readdir+ 批量属性优化）；
- `set_basic_info` 处理时间、只读、隐藏和系统属性。Windows 通过 WinFsp 按名称及句柄读取
  安全描述符。Redis 挂载默认支持用 `SetFileSecurityW` 修改文件和目录的 DACL。
  系统只会在写入成功后返回成功。普通改名、移入回收站和恢复保留同一 inode 的 DACL。
  覆盖改名时新文件沿用来源 inode 的权限。需要保留旧目标权限的编辑器可在替换前
  将目标 DACL 复制到临时文件。遇到共享冲突时保留两个文件，不能删除原件后重试。
- 尚未设置 DACL 时使用挂载角色生成的默认值。显式 DACL 支持标准允许和拒绝 ACE，重建后的
  安全描述符最多 8192 字节。拒绝空指针 DACL、对象 ACE、条件 ACE、所有者、组和 SACL 修改。
  Windows 工具若在更新 DACL 时同时提交属主和组，必须与当前返回的两个 SID 完全一致。
  为此，支持持久化的可写挂载在默认描述符中包含 `WRITE_OWNER`，实际变更 SID 的请求仍会失败。
  所有者和组仍分别显示为 SYSTEM 和 Administrators。Windows SID 和 POSIX UID 分别管理。
  新文件和目录按父目录的 OI、CI、IO、NP 标志继承标准 ACE。继承结果与创建目录项一起
  写入 Redis。已存在的子项不会被后台递归改权。命名流读取基础文件的权限。
- 编辑器保存时支持 `SetFileSecurityW(DACL | PROTECTED_DACL)`（`0x80000004`），
  并在读取时返回受保护标志。请求审计特权时返回 `ERROR_PRIVILEGE_NOT_HELD`，
  供 PowerShell `Set-Acl` 按普通 DACL 方式重试。也可使用 `icacls` 或 PowerShell 7 的
  `[IO.FileSystemAclExtensions]::GetAccessControl($item, [Security.AccessControl.AccessControlSections]::Access)`
  和 `[IO.FileSystemAclExtensions]::SetAccessControl($item, $acl)`。
- 升级前统一更新所有挂载，备份 Redis 时保留扩展属性。旧版本不读取新权限。
  FUSE 和直接访问元数据的进程不执行 Windows DACL。部署时仍需保证 POSIX 权限和挂载角色正确。
  在不支持原子更新扩展属性的后端，仍只允许普通文件原样复制合成 DACL。

### 子目录挂载和权限边界

- 在普通卷的挂载命令后加 `--subdir /projects/reports`，或在 YAML 顶层写
  `subdir: /projects/reports`。Linux FUSE 和 Windows 使用相同参数。
  目录必须已存在，逐级查找时拒绝符号链接、相对路径、空路径段与 `.`、`..`。
  省略参数或传入 `/` 挂载整卷。子树独立区分本地缓存，禁止从该视图操作整卷回收站。
  这只改变挂载视图。拥有 Redis 或对象存储凭据的进程仍有后端赋予的权限。
- Linux 上的 Redis 普通卷支持 `setfacl`、`getfacl`、目录默认 ACL、ACL mask
  与文件模式同步。默认 ACL 存在时用请求模式限制继承权限，否则应用 umask。
  SGID 目录传递组，新建子目录继续设置 SGID。sticky 目录限制删除和覆盖改名。
  挂载保留内核的 `nosuid` 策略，文件属性中记录的 setuid 和 setgid 位不会启用提权执行。
- Windows 相对链接使用 inode 的 `system.brewfs.winattrs`，只支持普通的卷内相对目标，
  例如 `nested\file.txt`。不接受绝对目标、父目录跳转、junction、跨盘目标或流名。
  仅可在空文件或空目录上设置。创建链接需要 Windows 授予相应权限。
  该记录由 Windows 解释，Linux 挂载只会看到占位文件或目录。不要混用旧版写客户端。
- 用 `deploy/winfsp/test-inheritance.ps1 -Root X:\ -PeerRoot Y:\` 在两个隔离测试挂载
  验证 DACL 继承。具备创建符号链接的权限时追加 `-CheckLinks`。
- 在同一卷上使用两个独立的可写测试挂载，分别验证原样复制、实际改权与恢复、带备份和不带备份
  的替换、共享冲突、打开句柄改名后刷新、旧路径复用及并发改名。脚本在测试根目录下新建独立子目录。

  ```powershell
  .\deploy\winfsp\test-replace.ps1 -Root X:\ -PeerRoot Y:\ -CheckPersistentAcl
  .\deploy\winfsp\test-rename.ps1 -Root X:\ -PeerRoot Y:\ -Rounds 25
  ```
- 重解析点仅支持上述相对链接，暂不支持硬链接。启用小型命名流后，`get_stream_info` 枚举主数据流和命名流。
- [WinFsp 2.1 的驱动派发](https://github.com/winfsp/winfsp/blob/v2.1/src/sys/fsctl.c)
  未实现 `FSCTL_SET_SPARSE`，BrewFS 无法直接为此控制码返回成功。
  可先用 `SetLength` 延长文件再写末尾，也可以直接跨过 EOF 写入。两种方式的空洞均读零。
  按 512 字节块统计的分配量是估计值，不能直接换算为对象存储的账单用量。
  依赖该控制码的程序仍会收到不支持错误。用 `test-file-operations.ps1` 验证两种写法，
  包括扩容至 64 MiB 后写末尾 4 字节、强制刷新和从另一挂载读回。
- Windows 客户端控制平面（Unix socket）未实现，Windows 侧的 `brewfs gc/info` 管理命令暂不可用；
- Windows 多客户端并发读写已验证（见 5.1 与 `winfsp-concurrency.md`）；Windows 与 Linux 同时挂载同一卷的跨平台并发锁/缓存一致性专项测试未做；
- **WinFsp 内核属性缓存**。默认 `FileInfoTimeout=0`，防止一个客户端截断并提交后，另一个客户端
  在旧句柄尚未关闭时重新打开仍获得旧长度，导致 `ReadAllBytes` 提前到达文件末尾。
  共享元数据路径会在打开时核对后端属性，可能增加元数据请求。单写者可显式设置
  `BREWFS_WINFSP_FILE_INFO_TIMEOUT_MS`，正值允许该时间内读到旧属性。其他默认值为
  `VolumeInfoTimeout=10s`、Redis 持久 DACL 的 `SecurityTimeout=0`（其他后端默认 5 秒），`DirInfoTimeout=0`；可用
  `BREWFS_WINFSP_*_TIMEOUT_MS` / `BREWFS_WINFSP_VPARAMS` 调整。目录缓存
  （DirInfoTimeout ≠ 0）仍会触发大目录截断（QY70 只列 385 / 总 9,465 条），默认关闭；
  打开文件属性缓存的 TTL 默认取元数据 TTL 与 30 s 的较小值。
  持久 DACL 的安全描述符默认不缓存，其他后端取元数据 TTL 与 10 s 的较小值。
  可用 `BREWFS_OPEN_FILE_CACHE_TTL_MS` 或挂载参数覆盖打开文件属性 TTL。
  显式配置仍独立生效。历史性能数据使用当时的配置。
- 多用户鉴权/权限：Windows 登录身份 + users.yaml 映射到 POSIX uid/gid/groups + 可选角色（RBAC
  能力）+ 可选 token，VFS 强制执行 POSIX 权限；详见 `doc/operations/winfsp-auth.md` 与
  `doc/operations/multitenancy.md`。身份为进程级，每用户需独立挂载；
- 中央 S3 读缓存与长 TTL 架构、部署与实测数据见 `doc/operations/central-cache.md` 与
  `deploy/s3-cache/`；
- 发布版二进制包含完整 debuginfo（约 59 MB），可后续 strip；
- 上传监控/异步取消与常驻服务：设计与运维说明见 `doc/operations/winfsp-upload-monitor.md` 与
  `doc/operations/winfsp-service.md`；实现细节以最终代码为准。

## 7. 复现步骤

```powershell
# 1) 构建（Windows）
$env:PROTOC="<tools>\protoc\bin\protoc.exe"
$env:LIBCLANG_PATH="<tools>\libclang\clang\native"
cargo build --release -p brewfs --bin brewfs-winfsp --no-default-features --features winfsp

# 2) 启动 Linux 侧元数据（示例：WSL Redis 监听 0.0.0.0:16379）
redis-server --port 16379 --bind 0.0.0.0 --protected-mode no

# 3) 挂载（Windows）
target\release\brewfs-winfsp.exe mount Z: `
  --data-backend s3 --s3-bucket brewfs-data --s3-endpoint http://<linux-server>:9000 `
  --meta-backend redis --meta-url redis://<linux-server>:16379/0
```

（本地联调时可用 `--data-backend local-fs --data-dir <dir>` 替代 S3。）
