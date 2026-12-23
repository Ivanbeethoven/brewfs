# BrewFS Windows 客户端使用与运维指南

用 `brewfs-winfsp.exe` 可以把 BrewFS 普通卷（`flat`）挂成 Windows 盘符或目录。资源管理器、编辑器和命令行通过 WinFsp 访问文件。交互式挂载自带托盘。Windows 客户端无需 WSL，管理员可以在独立的 Linux 主机运行 Redis 和兼容 S3 的存储。

本文以 Redis 元数据、RustFS 或其他兼容 S3 的数据桶为例。命令使用 PowerShell 7，示例盘符为 `X:`。已拿到配置的用户从[日常使用](#daily)开始，管理员从[准备卷和配置](#config)开始。先试界面可直接运行 `brewfs-winfsp.exe tray --demo`。

| 你要做的事 | 从这里开始 |
| --- | --- |
| 安装、查看版本、前台挂载、退出 | [日常使用](#daily) |
| 分配个人盘、团队盘、身份和缓存 | [准备卷和配置](#config) |
| 查看谁占用了文件、只读打开、收到释放提醒 | [多人编辑和托盘](#locks) |
| 确认保存完成、抢救失败上传 | [上传和恢复](#uploads) |
| 找回误删文件、判断何时释放容量 | [回收站](#trash) |
| 确认 ACL、改名、链接和命名流的支持范围 | [Windows 兼容性](#compat) |
| 登录自启、升级、哨兵切换、排障和交付验收 | [管理和排障](#ops) |

<a id="daily"></a>
## 1. 日常使用

### 安装和检查

1. 管理员从 [WinFsp 官方发布页](https://github.com/winfsp/winfsp/releases) 安装签名的 x64 运行时。本指南以 WinFsp 2.1 为基准。安装驱动需要管理员授权。如安装器提示重启，完成后再挂载。
2. 从管理员取得与其他写客户端版本一致的 `brewfs-winfsp.exe` 和本人的挂载配置。本文假设 EXE 在 `C:\BrewFS` 下。按管理员提供的 SHA-256 核对文件。开发测试包见 [WinFsp 工作流](../../.github/workflows/winfsp.yml)，该包是调试构建，另含 `demo-tray.cmd`，不包含驱动和生产凭据。
3. 在日常登录的 Windows 用户下打开 PowerShell，执行以下命令。演示只用虚构数据，不连接后端。看完从托盘菜单退出演示。

```powershell
$tool = 'C:\BrewFS\brewfs-winfsp.exe'
Get-Service -Name WinFsp.Launcher
Get-FileHash -LiteralPath $tool -Algorithm SHA256
& $tool --version
& $tool mount --help
& $tool tray --self-test
& $tool tray --demo
```

### 第一次挂载

请管理员先完成下一节的卷、用户映射和凭据下发。每次打开新终端都要重新设置 `$tool` 等 PowerShell 变量。不要同时启动服务和前台进程挂同一个位置。

```powershell
$tool = 'C:\BrewFS\brewfs-winfsp.exe'
$config = 'C:\ProgramData\BrewFS\personal-1001.yaml'
$env:BREWFS_WINFSP_USERS_FILE = 'C:\ProgramData\BrewFS\users.yaml'
$env:BREWFS_WINFSP_LOCK_LABEL = '小林 · 办公电脑'
if (Test-Path -LiteralPath 'X:\') { throw 'X: 已被占用' }
& $tool mount X: --config $config
```

看到 `BrewFS mounted at X: (WinFsp). Press Ctrl-C to unmount.` 后，保持这个窗口运行，在资源管理器打开 `X:\`。挂载失败请先查报错，遇到授权问题不要通过移除用户映射重试。

需要目录挂载时，将上面的最后一行换成 `& $tool mount 'C:\Work\Personal' --config $config`。父目录应存在且当前用户可写，挂载目录本身应尚不存在。后续命令的 `--mount` 要填实际挂载点。盘符和目录是本机入口，换盘符不会新建远端卷。

### 第二个窗口查状态和安全卸载

```powershell
$tool = 'C:\BrewFS\brewfs-winfsp.exe'
& $tool status --mount X:
& $tool locks --mount X:
& $tool status --mount X: --watch --interval-ms 1000
```

在监控窗口按 Ctrl+C 结束查看。卸载时先保存并关闭编辑器、等待复制完成，在监控中确认没有活动、待提交或失败项。重要文件按[上传检查](#uploads)核对。回到原来的 **mount 窗口**按 Ctrl+C，等进程正常退出、盘符和托盘图标消失后再关机。直接关闭窗口、强行结束进程或拔掉缓存盘都可能中断写回。仅退出托盘会停止提醒，挂载仍在。

<a id="config"></a>
## 2. 准备卷和配置

### 一人多设备和多人协作

| 场景 | 推荐配置 | 需要注意 |
| --- | --- | --- |
| 每人私有盘 | 稳定的用户 ID 对应独立卷、Redis 实例或复制组、对象桶和凭据 | 同一人不同电脑用同一套卷映射，各自使用独立的本机缓存。不同用户可在各自电脑使用相同的盘符 |
| 受管环境下只展示某个目录 | 管理员在同一卷预建 `/homes/u1001`，在挂载命令后加 `--subdir /homes/u1001` | 限制可见视图，共享容量和故障范围。持有整卷后端凭据的进程仍有对应权限 |
| 多人编辑项目 | 使用独立团队卷，例如挂 `Y:`，按角色和目录授权 | 参与写入的挂载要同步升级、开启写锁，并指向同一份元数据和同一个数据桶 |

子树路径须为卷内绝对路径，逐级目录都要存在且可访问，不能含符号链接、空段、`.` 或 `..`。指定失败时应修正路径或授权，禁止自动退回整卷。子树挂载不能访问整卷回收站。Redis 的不同 DB 编号共用实例资源和备份边界，不能提供每人独立的容灾或权限隔离。独立元数据卷不能共用一个未隔离的数据桶，否则对象名可能冲突。

### 示例配置

由管理员生成 `C:\ProgramData\BrewFS\personal-1001.yaml`，用 Windows 文件 ACL 保护配置、用户表和缓存，禁止其他用户读取或修改。示例的域名、桶名、端口、数据库号、密码占位符及盘符都要换成本卷的值。示例假设有受控的本地加密隧道将 `127.0.0.1:16379` 转到本卷的 Redis 写入口。普通 Redis URL 使用明文 TCP，勿在不受信任的网络直接传输。密码中的特殊字符应按 URL 编码。YAML 中 Windows 路径用单引号，避免把反斜线解释为转义。

```yaml
data:
  backend: s3
  s3:
    bucket: personal-1001
    endpoint: 'https://objects.example.invalid'
    region: us-east-1
    force_path_style: true
meta:
  backend: redis
  redis:
    url: 'redis://:REPLACE_WITH_URL_ENCODED_PASSWORD@127.0.0.1:16379/0'
cache:
  root: 'D:\BrewFS\cache\personal-1001'
compact:
  trash_retention_secs: null
  trash_gc_include_legacy: false
```

- S3 端点、区域和寻址方式要与对象存储匹配。管理员通过受管启动环境提供本卷的 `AWS_ACCESS_KEY_ID`、`AWS_SECRET_ACCESS_KEY` 等必要凭据。不要把密钥写进脚本、命令行、截图或工单。使用 S3 的账户无需持有 Redis 管理权限、哨兵或归档密钥。
- `cache.root` 选本机可写、容量充足的持久盘，放在挂载点之外。每个挂载使用独立目录。实际路径包含 `flat\<卷标识>`，以 `status --json` 的 `cache_root` 为准。切换配置或更换缓存盘前先处理旧目录的失败副本。
- 元数据记录文件名、权限、切片位置、会话和锁。文件内容在对象桶。本机负责缓存和待提交数据。开机后若意外看到空盘，先停止写入，核对卷标识、Redis 地址与 DB、桶、子树和登录用户。

### 身份和权限

从 [users.yaml 示例](../../deploy/winfsp/users.yaml.example) 开始。以下最小示例允许 `alice` 管理日常文件，`bob` 只读。换成实际 Windows 登录名和已分配的 UID、GID，管理员需要事先设置卷内目录权限。

```yaml
roles:
  writer:
    permissions: [read, write, create, rename, delete]
  viewer:
    permissions: [read]
users:
  alice:
    uid: 1001
    gid: 1001
    groups: [1001]
    role: writer
  bob:
    uid: 1002
    gid: 1002
    groups: [1002]
    role: viewer
```

挂载进程使用一个身份。共享电脑应按登录用户隔离进程、配置、缓存和可访问的挂载点。显式 `BREWFS_WINFSP_UID` 会优先于用户表，受管启动时应检查并移除不需要的身份覆盖。未配置身份映射时兼容旧版的默认 UID 为 0，生产环境要显式配置。若用户条目有 token，挂载前由受管环境提供匹配的 `BREWFS_WINFSP_TOKEN`。仅将 `trash` 或 `admin` 授予可查看并恢复整个卷数据的人员。角色、POSIX 权限和 Windows DACL 都会影响操作，详见[身份和角色](winfsp-auth.md)。

<a id="locks"></a>
## 3. 多人编辑和托盘

### 两台电脑打开同一份文件

假设小林和小周各自挂载同一个 Redis 团队卷，两端都使用当前版本并保持 `BREWFS_WINFSP_SINGLE_WRITER=1`（默认）。

1. 小林以可写方式打开 `报价单.xlsx`，本次挂载为这个 inode 取得写锁。仅浏览目录或读文件不会占用写锁。
2. 小周尝试写入、删除或替换同一个文件时会遇到共享冲突，应用可能显示“文件正由其他人使用”。托盘会标明文件名和已知的占用端。若应用支持只读打开，且权限和共享规则允许，小周可以选择只读查看。**客户端不会把一次写打开静默降级为只读**。若要长期禁止某人修改，给该用户配置只读角色。
3. 小林保存并关闭文件。等最后一个写句柄和待处理上传完成后，挂载释放锁。小周收到释放提醒后，应先另存自己的草稿，再重开远端最新版本，比对差异后保存。其他人可能在提醒发出后先取得写锁。
4. 如果编辑器读完文件就关闭句柄，另一台电脑可能在你编辑草稿时提交新版本。看到 **“文件已更新，已阻止覆盖”** 时，请保持编辑器打开，先用“另存为”把草稿保存在另一个文件名下，确认副本能打开后，再重新打开原文件对比。直接重试保存不会解除保护。

同一挂载上的多个本地句柄仍遵循 Windows 共享规则。跨客户端写锁依赖所有写者使用支持该协议的挂载。直接访问后端、旧客户端和不参加这个协议的其他入口不会被强制拦截。

### 查看和理解提醒

双击托盘图标或点击通知打开文件列表，可复制路径、打开所在目录。关闭列表后图标仍在。右键可暂停提醒或退出托盘。Windows “请勿打扰”可能隐藏气泡，仍可查看列表。如果只想用命令行，挂载前设置 `BREWFS_WINFSP_TRAY=0`。昵称仅用于显示。未指定昵称时，按可用的主机名和进程信息辨认对端。

```powershell
& $tool locks --mount X: --json
& $tool locks --mount X: --json --watch
```

| 状态 | 含义 | 下一步 |
| --- | --- | --- |
| `mine` | 本挂载持有的写锁 | 检查本机编辑器、后台保存任务及上传状态 |
| `blocked` | 本挂载最近尝试写入遇到冲突 | 选择只读、另存副本或等待通知。计时从本机首次冲突开始 |
| `unknown` | 暂时查不到可靠的占用状态 | 保留草稿，等待连接恢复。不能据此推断已解锁 |
| `released` | 最近一次查询确认该 inode 已无锁 | 重开并核对版本，重新申请写入 |
| `version_conflict` | 当前进程读过的文件已更新，本次覆盖被拒绝 | 先另存为副本，再重新打开原文件。即便对方已关闭文件也要检查版本 |

该列表仅显示本挂载持有的写锁和遇到的冲突。后台托盘隐藏且没有冲突时等待事件，正常读写无需额外轮询。打开列表或有待确认的冲突时约每两秒批量查询一次。桌面伴随模式每两秒查询本机控制管道。频繁运行 `status --watch` 会另行产生本机查询，用完后退出。

### 旧稿覆盖保护的范围

Redis 单写锁开启时，客户端在内存中保存最近读取过的普通文件版本，按挂载、发起打开的进程 ID 和卷内路径区分。重新以写方式打开或用临时文件覆盖目标时，在取得写锁后核对文件编号、长度和修改时间。为保护先移走原件再写入的保存流程，带删除权限的打开、删除和改名也可能被拦截。发现变化时客户端返回 Windows 错误 1306，某些应用和 `ReplaceFileW` 可能显示其他错误。托盘显示文件名和另存提示。修改时间被手动更改也可能触发拦截。如果内容变化但文件编号、长度和修改时间都保持不变，客户端无法察觉。版本冲突在列表中保留约一分钟，提示消失不代表草稿已经与远端同步。

读取复用打开时的属性，不为每次读写查询 Redis。仅对有读取记录的文档，在写入或删除前核对版本，在本人成功刷盘或写入结束时更新记录。客户端最多跟踪 8,192 条记录，重启挂载后清空。换进程或路径保存、从未读取内容、记录已淘汰、应用自动重新读取文件，或删除后重建等流程，可能无法识别旧稿。应用仍需保留草稿，关键文档应在应用层核对版本。此保护不会自动生成副本或合并差异。

<a id="uploads"></a>
## 4. 上传和恢复

### 保存到哪里了

写入经过客户端内存和写回流程，数据块进入对象桶后还需提交元数据。资源管理器复制结束或应用关闭文件时，远端仍可能在处理最后一批数据。普通文件关闭清理阶段最多等上传任务约 250 毫秒，超时后任务在后台继续。显式刷新、网络请求和删除另计。需要程序确认写回结果时调用 `FlushFileBuffers` 或 `FileStream.Flush($true)`，检查返回值或异常。

```powershell
$s = & $tool status --mount X: --json | ConvertFrom-Json
$s | Select-Object pid, mount_point, cache_root, data_backend, meta_backend
$s.backend
$s.uploads | Select-Object active, pending, failed, pending_upload_bytes, inflight_bytes, staged_bytes, last_error

$history = & $tool status --mount X: --all --json | ConvertFrom-Json
$history.summary
$history.files | Select-Object ino, path, state, metadata_committed, last_error
```

`status --json` 的 `uploads` 是当前概览，`--all --json` 返回 `summary` 和 `files`。历史记录有限。`backend.meta_ok` 只表示元数据探测结果。`writing` 表示仍在写入，`uploading` 表示正在传输，`committing` 表示正在提交元数据。即使进度达到 100%，写句柄仍可能存在。

- 安全退出前，先让应用关闭文件，等 `active`、`pending`、`pending_upload_bytes` 和 `inflight_bytes` 归零。检查 `failed`、`staged_bytes`、文件的 `metadata_committed`、`last_error` 和挂载日志。有未提交或失败数据时，保留源文件和当前挂载。
- 重要文件保留原件，待提交完成后从另一个独立挂载重新读取，对照长度和 `Get-FileHash -Algorithm SHA256`。跨端发布时可先写同目录临时文件，显式刷新成功后再改名。保存失败时不要先删旧文件。

### 后端暂时不可用

普通 UBC 分块上传连续失败后会尝试在 `<cache_root>\failed-uploads` 持久保存恢复副本，再按 1、2、4 秒间隔重试。WinFsp 默认开启扩展重试。原写入器仍持有切片且本地副本已成功保存时，再等待 8、16 秒各试一次。请求耗时另计，切片总期限为 180 秒。发生故障时显式刷新可能需要较长时间。此时先保留源文件和进程，检查本机空间、网络、元数据入口与 S3 可用性。正常成功的上传无需走该故障备份路径。

**最终失败时不要先重启、取消、清理缓存或覆盖远端文件。** 记录文件名、inode、时间、进程号、实际缓存路径和错误。若出现 `local backup failed`，立即在写入端尽量把可读内容另存到独立本机磁盘。恢复副本可能不完整。重挂时发现旧副本会告警，客户端不会自行将旧数据覆盖到现有远端路径。

### 离线抢救与主动取消

将同一卷、同一文件、同一写入会话的已完成 `.ubc` 副本复制到受限的本机目录，保留原件。不要使用 `.partial`，不要混合 v1、v2 或不同写入器的副本。输出必须是挂载点之外尚不存在的文件。示例假设仍有一份可以核对的原始文件。

```powershell
$expected = (Get-FileHash -LiteralPath 'D:\Source\report.bin' -Algorithm SHA256).Hash
& $tool recover --output 'D:\Rescue\report.recovered.bin' --expected-sha256 $expected 'D:\Rescue\a.ubc' 'D:\Rescue\b.ubc'
if ($LASTEXITCODE -ne 0) { throw '离线恢复未通过，保留全部副本' }
```

没有整文件哈希时可以省略 `--expected-sha256`，但需要另行验证原始长度和内容，尤其注意只有前缀的情况。不要用 `--sparse-size` 掩盖丢失的数据。恢复命令只生成本机新文件。核对后使用新文件名重新上传，确认无误再处理旧版本。详见[上传监控与恢复](winfsp-upload-monitor.md)。

`cancel` 用于明确放弃仍在进行的上传。它会清理相关未完成数据和元数据，不能通过回收站撤销。仅在确认源文件有副本、实例和 inode 正确时使用 `& $tool cancel --mount X: --ino 42 --json`，把 42 换成待取消文件的实际 inode。`accepted=true` 表示接受异步请求。继续查状态，确认终态并处理清理错误。不要把取消当作暂停或修复。

<a id="trash"></a>
## 5. 找回误删文件

BrewFS 回收站由卷管理。普通文件最后一个链接被删除后保留原路径、删除时间和已提交的数据，默认永久保留，仍占用 Redis 和对象桶空间。它与 Windows 桌面回收站分开，也无法撤销覆盖写入。恢复应在拥有 `trash` 或 `admin` 能力的整卷挂载上操作。

```powershell
$items = & $tool trash list --mount X: | ConvertFrom-Json
$items | Select-Object id, original_path, deleted_at, size
```

核对卷、原路径、时间和大小，再用清单中的 `id` 恢复。以下 42 是示例值。父目录必须存在，原路径不能被占用，恢复不会覆盖活文件。

```powershell
& $tool trash restore --mount X: --ino 42
& $tool trash list --mount X:
```

检查原路径的内容和 SHA-256。若同名文件已重建，先另存并核对现有版本，再由管理员选择保留位置。子树用户向管理员提供原路径和删除时间，管理员需计入子树前缀。

如确需七天后清理，将所有挂载的 `compact.trash_retention_secs` 显式设为 `604800`，按 `deleted_at` 计算。默认 `null` 永久保留，`0` 可能使下一轮就开始清理。默认每 600 秒分批扫描，实际回收还受积压、引用和存储可用性影响。旧记录默认受保护。已进入永久清理的条目无法恢复，改回 `null` 也不会撤销已领取的任务。详见[回收站和 GC](trash-gc.md)。

<a id="compat"></a>
## 6. Windows 兼容性和性能

以下适用于当前 Redis 普通卷，其他元数据后端的支持范围可能不同。使用老版本客户端、备份工具或同步软件前，先在测试卷验证它实际发出的文件操作。

| 功能 | 支持范围和使用建议 |
| --- | --- |
| 改名和原子保存 | 支持同卷改名、替换、编辑器常用的 DACL 复制及 `ReplaceFileW` 保存流程。权限、共享标志和对端写锁仍会阻止替换。出现“拒绝访问”时保留原件和临时文件，禁止先删原件再重试 |
| Windows ACL | 可用 `Get-Acl`、`Set-Acl` 或 `icacls` 读取和修改普通文件、目录的标准允许和拒绝 DACL。支持受保护 DACL 和创建时继承，结果持久化到 Redis。修改父目录不会在后台递归重写已有子项。要求 Windows 写 DACL 权限、挂载写入能力和 BrewFS 属主权限 |
| 权限边界 | 不支持更换所有者、组、SACL、对象或条件 ACE 等完整 NTFS 权限语义。Windows SID 与 POSIX UID 分开管理。Linux 的 POSIX ACL、目录 SGID 和 sticky 规则详见[权限说明](winfsp.md#子目录挂载和权限边界)。保留 `nosuid`，不会因为设置了模式位就获得提权执行 |
| 符号链接 | 允许卷内简单相对目标，例如 `nested\file.txt`，需要本机创建链接权限。拒绝绝对路径、`..`、跨盘目标和 junction。不支持 Windows 硬链接。Linux 端可能只看到占位文件或目录 |
| 稀疏文件 | 可越过 EOF 写入，空洞读为零，按已分配块报告占用。WinFsp 2.1 不支持显式 `FSCTL_SET_SPARSE`。依赖该调用的程序需要单独验证 |
| 文件名 | 默认区分大小写，不自动统一 Unicode NFC 和 NFD。`BREWFS_WINFSP_CASE_INSENSITIVE=1` 可启用 ASCII 大小写兼容，优先精确拼写，多个候选时拒绝歧义。开启会增加部分元数据查询 |
| 命名流 | 默认关闭。统一升级并确认备份能保存扩展属性后，各端可启用 `BREWFS_WINFSP_NAMED_STREAMS=1`。普通文件最多 16 个流，内容合计 64 KiB。请用 PowerShell 7 验证[写流工具](../../deploy/winfsp/write-stream.ps1)和实际应用的超限行为 |

### 对端为什么还看得到刚删除的文件

目录项、路径和已打开句柄的属性有不同缓存。Redis 挂载的路径和 inode 缓存默认约 **100 毫秒**。已有设置 `BREWFS_META_CACHE_TTL_MS=5000` 会保留较长的缓存，除非单独指定 `BREWFS_WINFSP_NAMESPACE_TTL_MS`。打开文件的属性缓存默认仍为 5 秒。资源管理器刷新、应用长期持有的句柄、网络和上传提交都会影响实际可见时间，100 毫秒不是跨端时限。

```powershell
Get-Item Env:BREWFS_WINFSP_NAMESPACE_TTL_MS, Env:BREWFS_META_CACHE_TTL_MS, Env:BREWFS_OPEN_FILE_CACHE_TTL_MS -ErrorAction SilentlyContinue
```

在各挂载的**启动环境**核对设置。只想缩短共享卷的目录可见延迟时，可在挂载前显式设置 `$env:BREWFS_WINFSP_NAMESPACE_TTL_MS = '100'` 再重新挂载。先检查旧环境和启动器，再实测两端创建、删除、重开延迟和 Redis 请求量。无须为此关闭数据块缓存。保留默认目录缓存设置，尤其对有大量条目的目录。

<a id="ops"></a>
## 7. 管理和排障

### 登录自启和服务

单用户推荐先验证前台挂载。需要登录自启时，管理员先审阅[注册脚本](../../deploy/winfsp/register-service.ps1)与[服务说明](winfsp-service.md)。脚本会修改 WinFsp Launcher 注册表、当前用户的登录启动项和部分用户环境变量。用专用服务名确认实例、登录用户、控制权限、启动目录和凭据来源。不要将含密码的 Redis URL 或 S3 密钥放进注册命令。脚本会拼接显式后端参数，部署前核对最终命令行，不能假定 YAML 会覆盖这些参数。

服务进程位于非交互会话，桌面显示由同一 EXE 的 `tray --mount` 模式负责。新版注册脚本可随登录启动这个伴随进程。已注册的默认实例可用以下命令查看。仅在缺少桌面托盘时手动执行最后一行。

```powershell
$launcher = 'C:\Program Files (x86)\WinFsp\bin\launchctl-x64.exe'
& $launcher info brewfs default
& $tool status --mount X:
& $tool tray --mount X:
```

确认已排空上传后可用 `& $launcher stop brewfs default` 停止实例，`& $launcher start brewfs default` 启动。替换实际服务名和实例名。桌面伴随模式最多等待挂载约 45 秒，挂载结束时退出。需要当前用户能读取实例记录并访问本机控制管道。注销服务前请审阅[卸载脚本](../../deploy/winfsp/unregister-service.ps1)的作用范围。

### 共享卷升级、持久化和故障切换

发布前在隔离卷按 [Windows 文件系统回归与压力测试](../testing/windows.md) 验证跨端写锁、原子替换、目录语义和混合读写。

一台服务器请使用[单 Redis 生产模式](redis-standalone.md)。挂载连接统一的会话转发入口，示例为 16379。网关确认本机 AOF 与提交记录后返回成功。主机故障期间需要等待恢复。多机环境按 [Redis 服务端部署手册](redis-deployment.md) 配置 Sentinel。两种模式都应在放行客户端之前完成恢复演练。

1. 盘点所有写入入口，暂停新写入，排空上传，处理失败项。备份 Redis、对象版本和配置映射，准备恢复演练。备份要包含 ACL、命名流等扩展属性。
2. 同步升级同一卷所有写客户端，统一锁、命名流、大小写和回收站策略。确认旧进程已退出。先在测试卷完成下一节的双端验收，再开放写入。不要仅回退其中一个客户端。
3. 普通 Redis 直连部署需要管理员单独验证持久化和恢复。启用[严格持久化与 Sentinel 部署](../../deploy/redis/README.md)时，所有客户端、会话、锁查询和后台任务必须连接同一个受控写入口。`meta.redis.url` 填写入口地址，不能填 Sentinel 端口或某台可变更角色的数据节点。
4. 严格模式使用 AOF 同步和主库加至少一个副本的落盘确认。切换中可能暂停服务。若无法确认新主保留了已确认的变更，入口拒绝继续转发。保存报错时保留本机草稿并检查当前版本，不要绕过入口写旧主、重放结果不明的操作或手工删锁。持锁进程崩溃后，先隔离旧进程并保留其写回目录，再由管理员核验和处理。启用[自动接管与会话转发](redis-gateway-ha.md)后，挂载仍使用一个稳定入口。已发送的写入若在收到答复前断线，可能返回 I/O 错误，务必先核实结果。
5. Linux 后端的定时归档需单独启用。示例每半小时执行一次，监控 `archive_state/last-archive.json` 和服务日志，未设置 `archive_state` 时回退到 `state/last-archive.json`。归档只含元数据，完整恢复还需要对应的对象版本。见[个人卷与灾难恢复](redis-recovery.md)。不得用历史 RDB 直接覆盖在线元数据或让旧卷接入生产桶。

### 常见故障

| 现象 | 建议顺序 |
| --- | --- |
| 盘符不见或挂载失败 | 核对 WinFsp 安装、进程退出日志、盘符冲突和登录会话。目录挂载检查父目录权限和目标是否已存在。不要删除来源不明的目录 |
| 找不到运行实例 | 用挂载时的用户执行 `status --mount X:`，必要时按 `--pid` 指定进程。核对 `%LOCALAPPDATA%\brewfs\winfsp` 下的实例记录和管道权限 |
| 能读不能写或保存被拒绝 | 先看 `locks` 和其他应用的共享模式，再检查角色的创建、改名、删除权限、父目录、POSIX 权限和 DACL。保留临时文件 |
| 复制卡住或读到旧内容 | 查询写入端的 `status --all --json`、最后错误和缓存空间，检查元数据入口与 S3，重开对端文件核对版本。不要仅凭进度条判断远端已提交 |
| 盘上删除后桶容量没降 | 查看回收站保留时间、旧记录保护和后台 GC 进度。不要手工删桶内对象、Redis 键或归档 |
| 没收到托盘通知 | 确认用了正确挂载、`locks --json` 中 `enabled` 为真、桌面会话有托盘、提醒未暂停。运行 `tray --demo` 区分系统通知设置和真实冲突 |

报告问题时附两端客户端版本和 EXE 哈希、Windows 与 WinFsp 版本、时区与时间、操作次序、错误码、脱敏的 `status` 和 `locks` 输出及日志。隐藏访问密钥、令牌、个人路径、内网地址和敏感文件名。

## 8. 交付前验证

**仅在独立可丢弃的测试卷上执行。** 下例创建一个随机文件，显式刷新并重开计算哈希。命令保留文件以便对端核验。示例假设当前会话已设置 `$tool`。

```powershell
$path = 'X:\brewfs-check-' + [guid]::NewGuid().ToString('N') + '.txt'
$bytes = [Text.Encoding]::UTF8.GetBytes('BrewFS Windows check')
$file = [IO.File]::Open($path, 'CreateNew', 'Write', 'Read')
try {
    $file.Write($bytes, 0, $bytes.Length)
    $file.Flush($true)
} finally {
    $file.Dispose()
}
$hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
$path
$hash
& $tool status --mount X: --all --json
```

对端若挂为 `Y:`，核对同名文件的大小和哈希。在测试卷上删除刚才的文件后，按第 5 节列出、核对并恢复。恢复后应重新读到相同哈希，成功恢复的条目不再出现在清单中。关闭并重新挂载后再次验证文件和权限。

以下为仓库根目录下的双挂载测试。`X:` 和 `Y:` 必须是同一测试卷、相同子树、独立缓存的两个空闲实例，具有必要的写入和改权权限。先确认两端都启用了写锁。脚本会创建、改写和删除测试文件，回收站仍会占用空间。

```powershell
.\deploy\winfsp\test-file-operations.ps1 -Root X:\ -PeerRoot Y:\ -CheckConcurrentWrites
.\deploy\winfsp\test-rename.ps1 -Root X:\ -PeerRoot Y:\ -Rounds 10
.\deploy\winfsp\test-replace.ps1 -Root X:\ -PeerRoot Y:\ -CheckPersistentAcl
.\deploy\winfsp\test-inheritance.ps1 -Root X:\ -PeerRoot Y:\
.\deploy\winfsp\test-peer-writers.ps1 -Root X:\ -PeerRoot Y:\
.\deploy\winfsp\test-lock-tray.ps1 -Root X:\ -PeerRoot Y:\ -ClientPath $tool
```

具备 Windows 创建符号链接权限时可为继承测试增加 `-CheckLinks`。两端开启命名流时可为文件操作测试增加 `-CheckStreams`。交换盘符重复检查，分别记录可见延迟。需要演练故障切换时参考[后端隔离验收](../../deploy/redis/README.md)，禁止在生产卷做主库停机测试。更多实现细节与历史测量见[WinFsp 实现报告](winfsp.md)。
