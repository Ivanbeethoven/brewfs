# BrewFS WinFsp 常驻服务（2026-12-15）

[WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp)

> 分支：`feature/winfsp`（不合入 main）
> 日期：2026-12-15
> 状态：**最终版（2026-12-15，按最终实现与实测更新）**。`brewfs-winfsp service`、WinFsp Launcher 注册、Startup 自启、`Recovery=1`、残留挂载点清理、`status` 查询与注册/卸载脚本均已落地并实测；本机已注册 `brewfs\default` 并运行（PID **28152**，Session 0）。剩余未决项（Task Scheduler `0xD0000022` 根因、多用户方案等）见第 12 节。
> 关联：[winfsp.md](winfsp.md)、[winfsp-handoff.md](winfsp-handoff.md)、[winfsp-upload-monitor.md](winfsp-upload-monitor.md)、[winfsp-auth.md](winfsp-auth.md)、[multitenancy.md](multitenancy.md)。

## 1. 目标与范围

### 1.1 背景与落地摘要

`brewfs-winfsp mount` 是手动前台进程；常驻服务把它做成登录后可自动恢复的挂载：

- `brewfs-winfsp service <MOUNT_POINT> [MountArgs]`：基于 `winfsp::service::FileSystemServiceBuilder`；
- WinFsp 服务类名 `brewfs`、实例名 `default`；`launchctl` 启停；
- 崩溃后 `Recovery=1` 自动重启；永久性启动失败每约 10 s 重试（不做紧密循环）；
- 登录自启用 **Startup 文件夹**（普通用户 token，无需管理员），不用计划任务；
- 启动前安全清理残留挂载点（空目录/WinFsp junction）；
- 状态查询复用 `brewfs-winfsp status` / `--pid` / `--mount`。

### 1.2 范围与边界

- **新增**：`service` 子命令、注册/卸载脚本、WinFsp Launcher 注册、`launchctl` 启停、Startup 自启、
  `Recovery=1`、残留挂载点清理、状态查询。
- **保留**：`brewfs-winfsp mount` 手动/调试入口不改变；`mount` 与 `service` 共用
  `start_mount`/`MountedWinFs::shutdown` 生命周期与配置解析。
- **不是 SCM 服务**：由 WinFsp 自带的 `WinFsp.Launcher`（Windows 服务）拉起 `brewfs-winfsp.exe`
  作为 WinFsp 服务类实例；`WinFsp.Launcher` 不做开机枚举。
- **不用计划任务**：实测 Task Scheduler 启动的进程（Limited / Highest / SYSTEM，前台 `mount` 或
  `launchctl start`）挂载均报 `STATUS_ACCESS_DENIED (0xD0000022)`，根因未定位；改用 Startup 文件夹 + 普通
  用户 token（见 6.3）。
- **仅目录挂载**：service 子进程位于 session 0；盘符挂载经 `FspServiceContextCheck`/`DefineDosDevice`
  失败（`0xD0000022`），当前方案不使用盘符；目录挂载不需要提权（普通用户进程实测成功）。
- **不改变**：`UploadBeforeCommit` 默认写回语义、身份/RBAC 语义、Linux FUSE 控制面。

### 1.3 验收目标与完成情况

| 目标 | 结果（2026-12-15 实测） |
|---|---|
| 注册并 `launchctl start` 后挂载可用、哈希一致 | ✅ 非提权启动挂载 1.1 s；100 文件 0 哈希不一致；当前注册实例 PID 28152 正常 |
| 杀进程后 `Recovery=1` 自动恢复、数据一致 | ✅ `Stop-Process -Force` 后 0.42 s 拉起新 PID 20432；100 文件 0 哈希不一致 |
| 重新登录后自动恢复挂载 | ✅ Startup 条目 `BrewFS WinFsp.cmd` 调用 `launchctl start brewfs default`（普通用户 token） |
| 显式停止后保持停止 | ✅ 非提权 `launchctl stop` 后进程/挂载点消失，+3 s 不重启 |
| 残留挂载点安全清理、不误删 | ✅ 崩溃残留 `Directory, ReparsePoint`（junction）被清理并重挂；非空普通目录报错不递归删 |
| `status` 查询在线/挂载点/PID/后端/上传/缓存 | ✅ `status --pid` 20/20 成功；`--json`/`--pid`/`--mount` 发现正常；`meta_health=ok` |
| 身份/RBAC 与策略一致 | ✅ 当前为 legacy root（未设 users 文件）；users.yaml + 多用户方案待后续验证 |

## 2. 组件与进程模型

### 2.1 `service` 子命令

**当前实现**（`src/winfsp/service.rs`、`src/bin/brewfs-winfsp.rs`、`src/winfsp/setup.rs`）：

- CLI：`brewfs-winfsp service <MOUNT_POINT> [MountArgs]`，与 `mount` 共用 `MountArgs`（位置参数
  挂载点或 YAML `mount_point`、`--config`、后端/缓存/身份参数）；`Command::Service(MountArgs)`。
  若 `--config` 中已有 `mount_point`，可省略位置参数。
- 流程：`winfsp_init()` → 构造 Tokio runtime → `FileSystemServiceBuilder`：
  - `with_start`：`setup::start_service_from_config(config)` 完成建栈 + 挂载 + 启动 monitor/控制面，
    返回 `Box<dyn MountedVolume>`；**返回前已挂载**；
  - `with_stop`：调用 `MountedVolume::stop()` → `MountedWinFs::shutdown()`（停控制面、删实例记录、
    停 monitor、卸载 WinFsp host）；
  - `build("brewfs", init)` → `start()` → `join()`；
- **启动失败退避**：`with_start` 失败时先 `eprintln!("[brewfs-winfsp] service start failed: ...")`，
  再 **sleep 10 s** 后返回错误；因此 `Recovery=1` 对永久性失败约每 **10 s** 重试一次，而不是
  紧密循环（修复前坏配置下 `service.err.log` 曾刷 2,532 行、约每 1–2 s 重启一次）。
- worker 线程内 `FspServiceAllowConsoleMode` + `FspServiceLoop`，支持控制台模式（Ctrl-C/CTRL-BREAK）；
- 启动前清理残留挂载点：service 路径下 `prepare_mount(args, service=true)` 调用
  `cleanup_stale_mount_point`（见 7.2）；手动 `mount` 仍走 `ensure_mount_point`（要求不存在）；
- 日志：服务模式用 `eprintln!`（stderr）→ Launcher 的 `Stderr` 重定向；正常启停为
  `upload monitor ready: ...` / `service instance started` / `unmounted <path>` / `service instance stopped`；
  无 per-request 噪声；`service.err.log` 路径见 3、4 节；
- 服务类名常量 `SERVICE_NAME = "brewfs"`；实例名 `default` 是 Launcher 层标识（当前 `service`
  不接收实例名参数）。

与 `mount` 的关系：

- `mount` 继续用于手动/排障（前台、Ctrl-C 卸载、盘符挂载），复用同一 `start_mount`/`shutdown`；
- `service` 是同一挂载栈的服务化壳，由 WinFsp Launcher 拉起（也可控制台直接运行 `service` 调试）；
- 两者共用配置与身份/环境变量。

### 2.2 WinFsp Launcher 的角色

- `WinFsp.Launcher` 是 Windows 服务（当前测试机：`Running`、`Automatic`）；
- 应用注册到 `HKLM\SOFTWARE\WOW6432Node\WinFsp\Services\<ClassName>`；
- `launchctl-x64.exe` 通过命名管道向 Launcher 发送 start/stop/info/list；
- Launcher 创建并管理应用进程（`<ClassName>` / `<InstanceName>`，本服务 `brewfs\default`）；
- `Recovery=1` 时，进程**非主动停止**而退出会被 Launcher 重启（见 7.1）；
- Launcher **不会**在开机时自动枚举并启动已注册服务（见 6.1）。

### 2.3 进程/会话与身份（含实测限制）

由 WinFsp 2.1 `launcher.c` 源码可确认：

- `RunAs` 缺省（未设置）为 `LocalSystem`：Launcher 在自身（LocalSystem）上下文 `CreateProcessW`；
  **不是**调用 `launchctl` 的用户令牌；
- `RunAs` 可取 `LocalSystem`、`LocalService`、`NetworkService`、`.`；
  - `.` 使用调用 `launchctl` 的客户端令牌；Launcher 复制该令牌并**显式放入 Launcher 所在的
    服务会话（session 0）**；环境块来自登录令牌（`CreateEnvironmentBlock`）；
- **本机实测的会话/启动限制**：
  - 经 **Task Scheduler** 启动的进程（Limited、RunLevel Highest 管理员、甚至 SYSTEM；无论前台
    `mount` 还是 `launchctl start` 服务）在 WinFsp 挂载时全部报
    `STATUS_ACCESS_DENIED (0xD0000022)`；同样命令从普通用户进程（`runas /trustlevel:0x20000`）
    和提权 shell 都成功。whoami 对比 task/普通进程的用户、组、特权、完整性级别、会话均一致，
    **根因未定位**；因此自启不用计划任务；
  - **目录挂载不需要提权**：普通用户进程挂载成功；当前 Startup 方案以普通用户 token 登录自启；
  - **service 子进程（session 0）不能用盘符**：实测 `FspServiceContextCheck`/`DefineDosDevice`
    路径失败（`0xD0000022`）；当前方案只使用目录挂载点（`C:\Users\<user>\...\BrewFS`）。

对 BrewFS 的直接影响：

- 当前注册方案：`RunAs=.` + Startup 文件（普通用户 token）→ `launchctl start brewfs default`。
  服务进程以**当前桌面用户**身份（环境/`USERDOMAIN\USERNAME`/用户级 `AWS_*`）运行并落入 session 0；
  `Security` 默认 `D:P(A;;RPWPLC;;;WD)` 允许普通用户 start/stop；
- 身份解析（`src/winfsp/setup.rs`）：优先 `BREWFS_WINFSP_UID/GID/GROUPS`；否则需
  `BREWFS_WINFSP_USERS_FILE` 并用 `BREWFS_WINFSP_USER` 或 `USERNAME`/`USERDOMAIN` 匹配，
  可选校验 `BREWFS_WINFSP_TOKEN`；未设 users 文件时退化为 legacy root（uid=0，当前测试机即此）；
- `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`、`BREWFS_*` 等需对服务进程可见：注册脚本把
  `AWS_*` 写入**当前用户**环境变量；`BREWFS_WINFSP_USERS_FILE`/`BREWFS_WINFSP_TOKEN` 等需自行
  配置为用户/机器环境变量（或由配置提供）。

## 3. 前置条件与部署清单

| 项 | 要求/说明 |
|---|---|
| WinFsp 运行时 | WinFsp 2.1（`C:\Program Files (x86)\WinFsp`）；`WinFsp.Launcher` 服务 Running/Automatic |
| `launchctl` | `C:\Program Files (x86)\WinFsp\bin\launchctl-x64.exe`（`start`/`stop`/`info`/`list`） |
| 可执行文件 | `brewfs-winfsp.exe`（`--features winfsp`）；`winfsp-x64.dll` 在 exe 同目录或走 `system` 特性 |
| 注册权限 | 仅**注册/卸载**需要管理员（写 `HKLM\SOFTWARE\WOW6432Node\WinFsp\Services` 与 Startup 条目/注册表）；日常启动/停止不需要管理员 |
| 配置 | 与 `mount` 相同的配置文件/参数（后端、S3/Redis、缓存目录等）；建议用 `--config` YAML 避免 `CommandLine` 过长（Launcher 上限约 512 字符；脚本 >480 字符会警告） |
| 凭据/环境 | `AWS_*` 由注册脚本写入当前用户环境；其他 `BREWFS_*` 需用户/机器环境变量或配置 |
| 身份 | users.yaml（可选 token）或 legacy root；与当前登录用户匹配（服务进程用当前用户 token） |
| 挂载点 | **仅目录挂载点**，且必须不存在（WinFsp 用 `FILE_CREATE` 创建；预存在会报对象已存在错误）；service 启动前会清理空目录/junction 残留（7.2）；**不要用盘符**（session 0 不支持） |
| 日志 | 注册表 `Stderr` 默认 `%P\AppData\Local\brewfs\winfsp\service.err.log`（`%P`=调用者 profile 目录）；脚本会创建日志目录；`unregister -RemoveLogs` 可清理 |
| 自启 | Startup 条目 `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\BrewFS WinFsp.cmd`（普通用户登录时运行） |
| 当前环境状态 | 截至 2026-12-15：已注册 `brewfs\default` 并运行（PID **28152**，Session 0）；Startup 条目存在；`BrewFS WinFsp` 计划任务不存在（已删除旧任务） |

## 4. 注册：WinFsp Launcher 注册表键

### 4.1 键位置

```text
HKLM\SOFTWARE\WOW6432Node\WinFsp\Services\<ClassName>
```

- 64 位系统上位于 32 位注册表视图（`WOW6432Node`）；`fsreg.bat` 使用 `reg add ... /reg:32`。
- 只查询该精确路径；**不要递归读取 `HKLM\SOFTWARE\WinFsp`**（PowerShell 递归可能栈溢出，见
  [winfsp-handoff.md](winfsp-handoff.md) 已知坑），用 `reg query` 或 `fsreg.bat`。
- 服务类名 `brewfs`（`src/winfsp/service.rs::SERVICE_NAME`）；实例名默认 `default`（`launchctl start brewfs default`）。

### 4.2 值说明（WinFsp 2.1）

| 值 | 类型 | 说明 |
|---|---|---|
| `Executable` | REG_SZ | 可执行文件绝对路径；**必填** |
| `CommandLine` | REG_SZ | 传给可执行文件的参数；Launcher 自动在前面加 `%0`（即 `Executable`），**不要重复写 `%0`**；支持 `%1..%9`（`launchctl` 传入参数）、`%T`（UTC 时间戳）、`%U`（客户端用户名）、`%P`（客户端 profile 目录）与 `%\...%` 路径模式；上限约 512 字符（脚本 >480 警告） |
| `WorkDirectory` | REG_SZ | 子进程工作目录；脚本设为 exe 所在目录（`.` 在 WinFsp 中表示 exe 目录） |
| `RunAs` | REG_SZ | `LocalSystem`（WinFsp 缺省）/`LocalService`/`NetworkService`/`.`（调用者令牌，仍置于 session 0）。BrewFS 注册脚本默认 `.` |
| `Security` | REG_SZ | 控制权限 SDDL；缺省仅 SY/BA 可控（`D:P(A;;RPWPLC;;;SY)(A;;RPWPLC;;;BA)`）；**BrewFS 脚本默认 `D:P(A;;RPWPLC;;;WD)`**（允许普通用户 start/stop，Startup 方案必需）；传 `-Security 'D:P(A;;RPWPLC;;;SY)(A;;RPWPLC;;;BA)'` 可收窄，但那样只能提权启停，Startup 普通用户启动会失败 |
| `Stderr` | REG_SZ | 错误/日志重定向文件（追加打开；支持参数替换）；BrewFS 默认 `%P\AppData\Local\brewfs\winfsp\service.err.log` |
| `JobControl` | REG_DWORD | 1（默认）：子进程加入 Launcher 的 Job（Launcher 退出时随 Job 关闭被终止）；BrewFS 写 1 |
| `Recovery` | REG_DWORD | **1 = 进程非主动停止而退出后自动重启**；BrewFS 写 1；启动失败由 10 s 退避限制频率（2.1） |
| `Credentials` | REG_DWORD | 是否要求密码（本服务不使用；BrewFS 写 0） |
| `AuthPackage` / `AuthPackageId` | REG_SZ / REG_DWORD | 未文档化；本服务不使用 |
| `Agent` | REG_SZ | 未文档化；本服务不使用 |

> 这些值来自 WinFsp 源码 `src/dll/launch.c`、`src/launcher/launcher.c` 与 WinFsp 文档
> `WinFsp-Registry-Settings.md` / `WinFsp-Service-Architecture.asciidoc`；BrewFS 实际取值见 4.3。

### 4.3 注册：当前脚本与当前本机注册

**推荐**（管理员 PowerShell）：

```powershell
.\deploy\winfsp\register-service.ps1 `
  -Executable 'C:\Program Files\BrewFS\brewfs-winfsp.exe' `
  -MountPoint 'C:\Users\alice\Desktop\BrewFS' `
  -ConfigPath 'D:\brewfs-cache.yaml' `
  -DataBackend s3 -S3Bucket brewfs-volume -S3Endpoint http://127.0.0.1:9002 `
  -S3Region us-east-1 `
  -MetaBackend redis -MetaUrl redis://127.0.0.1:16379/8 `
  -AwsAccessKey '<key>' -AwsSecretKey '<secret>' -AwsRegion us-east-1
```

脚本行为（最终版 `deploy/winfsp/register-service.ps1`）：

- 生成 `CommandLine`：`service "<MountPoint>" [--config ...] [--data-backend s3 --s3-bucket ...
  --s3-endpoint ... --s3-region ... --s3-force-path-style true --s3-disable-payload-checksum true]`
  或 `--data-backend localfs --data-dir ...`，以及 `--meta-backend ... --meta-url ...`、可选
  `-ExtraArgs`（Launcher 自动前置 `%0`；>480 字符警告，上限约 512）；
- 写注册表（`ServiceName` 默认 `brewfs`）：`Executable`、`CommandLine`、`RunAs=.`、
  `Security=D:P(A;;RPWPLC;;;WD)`、`Stderr=%P\AppData\Local\brewfs\winfsp\service.err.log`、
  `WorkDirectory=<exe 目录>`、`JobControl=1`、`Recovery=1`、`Credentials=0`；
- **登录自启**：写 Startup 条目 `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\BrewFS WinFsp.cmd`，
  内容：
  ```bat
  @echo off
  rem Start the BrewFS WinFsp service instance at logon (normal user token).
  "C:\Program Files (x86)\WinFsp\bin\launchctl-x64.exe" start brewfs default >nul 2>&1
  exit /b 0
  ```
  `-NoAutoStart` 会删除该 Startup 条目；**不再创建计划任务**（`-TaskName` 参数已删除）；
- 若给 `-AwsAccessKey`/`-AwsSecretKey`，写入**当前用户**环境变量（`AWS_ACCESS_KEY_ID`、
  `AWS_SECRET_ACCESS_KEY`、`AWS_REGION`、`AWS_EC2_METADATA_DISABLED=true`）；
- 默认启动实例并等待挂载点出现（最长 30 s），就绪后运行 `brewfs-winfsp status`；`-NoStart` 跳过启动；
- 卸载：`deploy\winfsp\unregister-service.ps1`：`launchctl stop` → 删除 Startup 条目（`-KeepAutoStart`
  保留）→ 清理旧版 `BrewFS WinFsp` 计划任务 → 删除注册表项；`-RemoveLogs` 同时删
  `%LOCALAPPDATA%\brewfs\winfsp\service.err.log`。

**当前本机实际注册（2026-12-15，已生效并运行）**：

| 项 | 值 |
|---|---|
| 服务/实例 | `brewfs\default`（PID **28152**，Session 0，由非提权 `launchctl` 启动） |
| Executable | `C:\Users\Lenovo\Documents\deepseek-harness\default-workspace\brewfs-win\target\release\brewfs-winfsp.exe` |
| MountPoint | `C:\Users\Lenovo\Desktop\BrewFS-Test` |
| Config / cache | `D:\winfsp-manual-1322.yaml`；cache `D:\winfsp-manual-cache-1322` |
| 卷 | S3 `brewfs-manual-20261215-1322` @ `http://172.30.252.28:9002`；Redis `redis://172.30.252.28:16379/8` |
| CommandLine | `service "C:\Users\Lenovo\Desktop\BrewFS-Test" --config "D:\winfsp-manual-1322.yaml" --data-backend s3 --s3-bucket "brewfs-manual-20261215-1322" --s3-endpoint "http://172.30.252.28:9002" --s3-region us-east-1 --s3-force-path-style true --s3-disable-payload-checksum true --meta-backend redis --meta-url "redis://172.30.252.28:16379/8"` |
| RunAs / Security | `.` / `D:P(A;;RPWPLC;;;WD)` |
| Stderr | `%P\AppData\Local\brewfs\winfsp\service.err.log` |
| JobControl / Recovery / Credentials | 1 / 1 / 0 |
| 自启 | Startup `BrewFS WinFsp.cmd` → `launchctl-x64.exe start brewfs default` |
| 状态 | `status` 正常：`meta_health=ok`，cache 约 **1.10 GB**；`p0run-2/large1g.bin` SHA-256 匹配（读+哈希 17.45 s）；`p1run-1/2/large1g.bin` 不存在；`batch2`/`shared` 各 100 文件、`g5run-001..030`、`large-1GiB.bin` 均在 |

手动/最小等价注册（`fsreg.bat` 只写 Executable/CommandLine/JobControl/Security，其余需 `reg add`）：

```bat
"C:\Program Files (x86)\WinFsp\bin\fsreg.bat" brewfs ^
  "C:\Program Files\BrewFS\brewfs-winfsp.exe" ^
  "service C:\BrewFS --config C:\ProgramData\BrewFS\winfsp.yaml" ^
  "D:P(A;;RPWPLC;;;WD)"
reg add "HKLM\SOFTWARE\WOW6432Node\WinFsp\Services\brewfs" /v RunAs /t REG_SZ /d "." /f
reg add "HKLM\SOFTWARE\WOW6432Node\WinFsp\Services\brewfs" /v Recovery /t REG_DWORD /d 1 /f
reg add "HKLM\SOFTWARE\WOW6432Node\WinFsp\Services\brewfs" /v JobControl /t REG_DWORD /d 1 /f
reg add "HKLM\SOFTWARE\WOW6432Node\WinFsp\Services\brewfs" /v Stderr /t REG_SZ ^
  /d "C:\Users\alice\AppData\Local\brewfs\winfsp\service.err.log" /f
```

- 管理员权限执行；`Security` 默认 `WD` 适用于 Startup 普通用户方案；收窄到 SY/BA 则只能提权启停。
- `RunAs=.` 要求调用者（登录任务/Startup 用户）被 `Security` 允许 start/stop；默认 SDDL 允许。
- 服务进程的环境变量/身份不由注册表注入：脚本把 AWS 凭据写当前用户环境；`BREWFS_WINFSP_USERS_FILE`
  等需自行配置为用户/机器环境变量或配置。
- 卸载：`unregister-service.ps1`，或 `fsreg.bat -u brewfs` / `reg delete "HKLM\SOFTWARE\WOW6432Node\WinFsp\Services\brewfs" /f`。

## 5. 启停与状态查询

### 5.1 `launchctl`（WinFsp Launcher 层）

```powershell
$ctl = 'C:\Program Files (x86)\WinFsp\bin\launchctl-x64.exe'

# 启动实例；Args... 会作为 %1..%9 传给注册表 CommandLine
& $ctl start brewfs default

# 查看已启动实例（ClassName/InstanceName 对）
& $ctl list

# 查看某实例的类名、实例名与实际命令行
& $ctl info brewfs default

# 停止（先发 CTRL-BREAK，超时后强制终止）
& $ctl stop brewfs default
```

- **非提权即可启停**：`Security` 默认 `D:P(A;;RPWPLC;;;WD)` + `RunAs=.`，普通用户（`runas /trustlevel:0x20000`
  等价方式）调用 `launchctl start/stop` 实测成功；`register-service.ps1`/`unregister-service.ps1`
  本身需管理员（写 HKLM/Startup）。
- `start` 返回 `OK` 只代表 Launcher 已创建进程；`register-service.ps1` 会轮询挂载点（最长 30 s）
  并运行 `status`。实测正常启动挂载耗时 **1.1 s**。
- `stop` 先发 CTRL-BREAK；超时后 Launcher 强制终止；显式 `stop` 后 `Recovery=1` 不重启。
- 多个实例问题：同机多用户/多实例需不同实例名（当前脚本默认 `brewfs/default`，单实例）。

### 5.2 `brewfs-winfsp status`（BrewFS 应用层）

`service` 挂载复用 `start_mount`：成功后同样写 `%LOCALAPPDATA%\brewfs\winfsp\<pid>.json` 并启动控制面，
因此 `status`/`cancel` 对服务实例可用；服务停止/卸载时由 `MountedWinFs::shutdown` 删除记录并关闭控制面。

```powershell
brewfs-winfsp status --pid 28152
brewfs-winfsp status --mount C:\Users\Lenovo\Desktop\BrewFS-Test
brewfs-winfsp status --json
```

实测（service 实例 PID 18852 / 28152）：

- `status --pid` **20/20** 成功（0 失败）；`status --json` 发现 pid/mount 正常；`--pid` 与 `--mount`
  发现均正常；`meta_health=ok`；`cache_bytes` 约 1.10 GB；
- 控制管道 `\\.\pipe\brewfs-winfsp-<pid>` 的 233 竞态已修复（见
  [winfsp-upload-monitor.md](winfsp-upload-monitor.md) 3.3/8.7）；`--watch` 遇错打印并继续轮询；
- `status`/`cancel` 字段与 CLI 细节见 [winfsp-upload-monitor.md](winfsp-upload-monitor.md)。

> `brewfs-winfsp status` 查询**挂载进程的应用层状态**；`launchctl info/list` 查询 **Launcher 的进程
> 管理状态**。排障时两者结合看。

### 5.3 切换到另一个卷

1. 管理员执行 `deploy\winfsp\unregister-service.ps1`（停止实例、删 Startup 条目与旧计划任务、删注册表项；
   可加 `-RemoveLogs`）；
2. 用新卷参数重新运行 `register-service.ps1`：新 `-MountPoint`、`-ConfigPath`、`-S3Bucket`/`-S3Endpoint`、
   `-MetaUrl`（以及 `-DataBackend localfs -DataDir` 等）；
3. 客户端 `cache.root` 必须按卷隔离/清空（新卷用新目录）；旧卷数据/对象按需保留或清理；
4. 新注册后脚本自动启动并等待挂载点，再 `status` 确认。

> 当前本机注册的卷是 `brewfs-manual-20261215-1322`/DB8；切换卷不改变文档约定。多用户/多实例场景需
> 不同的 Startup 条目/实例名/挂载点（未实测，见 12 节）。

## 6. 登录自启

### 6.1 WinFsp Launcher 不做开机枚举

已核对 WinFsp 2.1 源码：`launcher.c` 没有开机时枚举 `Services` 注册表并自动启动实例的逻辑
（没有 `RegEnumKeyEx`/AutoStart 枚举）。`Recovery=1` 只负责「已启动且未主动停止的实例崩溃后
重启」，不是开机自启。因此需要外部触发器；当前方案见 6.2。

### 6.2 当前方案：Startup 文件夹（普通用户登录时运行）

`register-service.ps1` 默认创建：

```text
%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\BrewFS WinFsp.cmd
```

内容：

```bat
@echo off
rem Start the BrewFS WinFsp service instance at logon (normal user token).
"C:\Program Files (x86)\WinFsp\bin\launchctl-x64.exe" start brewfs default >nul 2>&1
exit /b 0
```

- 用户登录时由 Explorer 以**普通（未提权）用户 token** 运行 → `launchctl start brewfs default`
  → Launcher 以 `RunAs=.` 使用该用户令牌（仍放入 session 0）启动 `service ...`；
- 目录挂载**不需要提权**（普通用户进程实测成功）；Startup 方案不需要管理员，也不需要计划任务；
- `Security` 默认 `WD` 允许该用户 start；`-NoAutoStart` 会删除该 Startup 条目；`unregister-service.ps1`
  同时删 Startup 条目、旧版计划任务与注册表项；
- 停止自启：删除 Startup 条目（脚本 `-NoAutoStart` 或手动）；运行中停止用 `launchctl stop brewfs default`；
- 当前本机 Startup 条目已存在（`BrewFS WinFsp.cmd`，15:56:30 生成）。

### 6.3 为什么不用计划任务（实测限制）

本机实测（2026-12-15）：

- 通过 **Task Scheduler** 启动的进程——包括 Limited、RunLevel Highest 管理员、甚至 SYSTEM；无论
  前台 `brewfs-winfsp mount` 还是 `launchctl start` 服务——在 WinFsp 挂载时**全部**报
  `STATUS_ACCESS_DENIED (0xD0000022)`；
- 同样的命令从普通用户进程（`runas /trustlevel:0x20000`）和提权 shell 都**成功**；
- 对比 task 启动进程与普通进程的 whoami：用户、组、特权、完整性级别、会话均一致；
  **根因尚未定位**；
- 结论：登录自启不用计划任务，改用 Startup 文件夹 + 普通用户 token（6.2）；目录挂载无需提权，
  因此不需要管理员。旧版脚本创建的计划任务会被 `unregister-service.ps1` 清除。

### 6.4 盘符挂载限制

- service 子进程位于 session 0；实测盘符挂载经 `FspServiceContextCheck`/`DefineDosDevice` 路径失败
  （`0xD0000022`）；
- 当前方案**只使用目录挂载点**（`-MountPoint`，如 `C:\Users\<user>\Desktop\BrewFS`）；
- 需要盘符时请用前台 `brewfs-winfsp mount Z: ...`（管理员会话），不要用于常驻服务。

### 6.5 其他说明

- 开机（未登录）自启（ONSTART/SYSTEM）当前未采用：SYSTEM 令牌与 users.yaml 不匹配，且计划任务
  存在上述 0xD0000022 限制；
- 直接以登录任务运行 `brewfs-winfsp service`（不经 Launcher）也未采用；当前链路为 Startup →
  `launchctl start` → Launcher → `service`，以保留 `Recovery=1` 等恢复语义；
- 多用户：当前为单实例 `brewfs/default`，Startup/用户级 `AWS_*` 均针对运行 `register-service.ps1`
  的用户；同机多用户各自的实例名/挂载点/`cache.root` 方案未实测（见 12 节）。

## 7. 崩溃恢复与残留挂载点

### 7.1 `Recovery=1` 行为（含启动失败退避）

- 仅当实例曾被成功 `start`（`Started=true`）且未被主动 `stop`（`Stopped=false`）而进程退出时，
  Launcher 自动重新启动同一命令/参数；
- 显式 `launchctl stop` 设置 `Stopped=true`，不会重启（实测 stop 后 +3 s 不重启）；
- **崩溃恢复实测**：`Stop-Process -Force` 后 **0.42 s** 拉起新进程（PID 18852 → 20432），挂载恢复、
  100 文件哈希 0 不一致（见 8.1）；
- **启动失败退避**：`with_start` 失败会先写 `service start failed: ...`，然后 sleep **10 s** 再返回
  错误；`Recovery=1` 因此约每 **10 s** 重试一次。修复前坏配置下 `service.err.log` 曾刷 2,532 行、
  约每 1–2 s 重启一次；修复后不会紧密循环，但永久性失败会持续每 ~10 s 重试（需修配置/用
  `launchctl stop` 止血）；
- 未发现 Launcher 提供退避/最大重试配置；BrewFS 侧仅通过上述 10 s sleep 限速。

### 7.2 残留挂载点清理（已实现并实测）

- `ensure_mount_point` 要求目录挂载点**不存在**（WinFsp 以 `FILE_CREATE` 创建；预存在会报
  `0xD0000035` 对象已存在）；
- **崩溃残留实测**：`Stop-Process -Force` 后挂载点仍存在，属性 `Directory, ReparsePoint`（WinFsp
  junction）；`Recovery=1` 重启时 `cleanup_stale_mount_point` 调用 `std::fs::remove_dir` 清掉
  junction，WinFsp 重新创建并挂载成功（0.42 s 内新 PID 就绪）；
- 当前 `cleanup_stale_mount_point` 规则（仅 `service` 路径调用）：
  1. 盘符挂载点（`Z:` 形式）：跳过；
  2. 路径不存在：直接继续；
  3. 路径存在：尝试 `std::fs::remove_dir`（空目录/目录重解析点/junction 可删），成功打印
     `[brewfs-winfsp] removed stale mount point ...`；失败（如**非空普通目录**）报错退出：
     `stale mount point '...' exists and could not be removed as an empty directory or WinFsp junction`，
     **不会递归删除内容**；
  4. 清理后由 WinFsp 重新创建目录挂载点；
- 手动 `mount` 不执行该清理，仍走 `ensure_mount_point`（目录已存在即报错）。

### 7.3 崩溃/重启后的数据一致性

- **实测**：service 停止→重启后 `/p1run-3/large1g.bin` 不存在（不复活）；`svcrun-1` 100 文件 0 哈希
  不一致；`done-test/small-001.bin` 哈希一致；
- 当前注册实例（PID 28152）数据核对：`p0run-2/large1g.bin` SHA-256
  `E0E0C7CE934241D028438B51E27C8FFC1802FD76CE21F671935ADE8F58C7BDF7` 与源一致（读+哈希 17.45 s）；
  `p1run-1/large1g.bin`、`p1run-2/large1g.bin` 不存在；`batch2` 100 文件、`shared` 100 文件、
  `g5run-001..030`、`large-1GiB.bin` 均在；冒烟复制 `/svc-smoke/small-001.bin` 后
  `completed_total=1`、哈希一致并已删除；
- 上传恢复/取消后的不复活与 GC 见 [winfsp-upload-monitor.md](winfsp-upload-monitor.md) 7.4。

## 8. 验收与实测结果

> 以下为 2026-12-15 实测；原始日志见工作区 `_scratch/service-test.txt`（未入库）与
> `%LOCALAPPDATA%\brewfs\winfsp\service.err.log`。

### 8.1 service-test（测试卷；PID 18852 → 20432）

| 项 | 结果 |
|---|---|
| 启动方式 | 非提权（`runas /trustlevel:0x20000` 等价）→ `launchctl start brewfs default`；挂载耗时 **1.1 s**；PID 18852，Session 0 |
| 状态/发现 | `status --pid` **20/20** 成功；`status --json` 发现 pid/mount；`--mount` 发现 pid；`meta_ok=true` |
| 写入 100 个小文件（51,560,355 B） | 客户端 **0.518 s**；`completed_total=100`、`pending=0`；哈希 0 不一致 |
| 崩溃恢复 | 15:54:46.5 `Stop-Process -Force`；残留挂载点 `Directory, ReparsePoint`；`Recovery=1` **0.42 s** 拉起新 PID 20432；`cleanup_stale_mount_point` 清理并重挂；`status` rc=0、`meta_ok=true`；100 文件 0 哈希不一致 |
| 非提权显式停止 | 进程退出、挂载点消失；+3 s 不再重启（`Stopped` 生效） |
| 日志 | 无 per-request 噪声；正常为 `upload monitor ready` / `service instance started` / `unmounted` / `service instance stopped`；修复前坏配置曾 2,532 行/1–2 s 重启，已加 10 s 退避 |

### 8.2 当前真实注册与运行（PID 28152）

- 注册表/Startup/CommandLine 见 4.3；服务运行在 **Session 0**，由非提权 `launchctl` 启动；
- `status` 正常（`meta_health=ok`、cache 1.10 GB）；数据核对结果见 7.3；
- 当前卷：`brewfs-manual-20261215-1322` / Redis DB8；挂载点 `C:\Users\Lenovo\Desktop\BrewFS-Test`；
- `BrewFS WinFsp` 计划任务不存在（Startup 方案）。

### 8.3 待补验收

- 注销/重新登录后的 Startup 自启端到端（当前 Startup 条目已就位；`service-test` 用等价普通用户方式
  验证了启动链路）；
- users.yaml/RBAC + 多用户实例；`-Security` 收窄后的提权启停；盘符 service 模式（当前不支持）；
- Task Scheduler `0xD0000022` 根因（不影响当前 Startup 方案）。

## 9. 故障排查

| 现象 | 可能原因/检查 |
|---|---|
| `launchctl start` 返回 `KO launcher: error ...` | 类名不存在/注册表路径错误（确认 `WOW6432Node`）；权限不足（`Security` SDDL）；实例已在运行；`WinFsp.Launcher` 未运行 |
| 进程启动后立刻退出/循环重启 | 看 `%LOCALAPPDATA%\brewfs\winfsp\service.err.log` 的 `service start failed: ...`；挂载点非空残留；配置/路径错误；身份不匹配；后端不可达。加 10 s 退避后会约每 10 s 重试；用 `launchctl stop brewfs default` 止血 |
| 日志 `stale mount point '...' exists and could not be removed ...` | 挂载点是非空普通目录/其他残留；不要递归删除；人工确认后移走或清空；`service` 只会安全删除空目录/junction |
| `0xD0000022` / `STATUS_ACCESS_DENIED` | 若由 **Task Scheduler** 启动：已知限制（6.3），改用 Startup 普通用户方案；若在 service 子进程用**盘符**：不支持（6.4），改目录挂载；若普通用户进程也失败：看是否管理员令牌/会话问题 |
| Startup 登录后没挂载 | 检查 `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\BrewFS WinFsp.cmd` 是否存在且内容正确；`launchctl list`；`service.err.log`；是否手工删过条目或 `-NoAutoStart` |
| `status` 报无实例 / 233 / 连接失败 | 确认挂载进程存活与实例记录；233 竞态已在当前实现修复（[winfsp-upload-monitor.md](winfsp-upload-monitor.md) 3.3/8.7）；确认使用最新 exe |
| 修改 users.yaml 不生效 | 身份在挂载时解析一次；需重启实例/重新 `launchctl start`；服务环境变量需用户/机器级持久化 |
| 凭证/后端配置不生效 | 服务进程使用当前用户环境（注册脚本写用户级 `AWS_*`）；`BREWFS_*` 需持久环境变量或配置；确认 `launchctl info brewfs default` 的 CommandLine |
| 主动停止后又被拉起 | 未调用 `launchctl stop`（直接杀进程会触发 `Recovery`）；确认 `Stopped` 语义 |
| PowerShell 读注册表崩溃/栈溢出 | 不要递归读 `HKLM:\SOFTWARE\WinFsp`；用精确路径 `reg query` 或 `fsreg.bat` |

## 10. 安全与多用户

- **最小权限/控制面**：WinFsp 缺省 `Security` 只允许 SY/BA；BrewFS 脚本默认 `D:P(A;;RPWPLC;;;WD)`
  以允许普通用户（Startup）启停；生产若无需普通用户启动可收窄为
  `D:P(A;;RPWPLC;;;SY)(A;;RPWPLC;;;BA)`（但 Startup 普通用户启动会失败，需改提权启停）。
- **运行身份**：`RunAs=.` + Startup 普通用户 token；进程仍位于 session 0、使用目录挂载；
  WinFsp 缺省 `LocalSystem` 仅作源码事实说明。
- **凭据**：users.yaml 的 token、S3 凭据当前可能为明文/环境变量；脚本把 AWS 凭据写入**当前用户
  环境变量**（`HKCU\Environment`，明文）。避免把密钥写进注册表 CommandLine（`launchctl info` 可见），
  生产建议受限配置文件/凭据存储。
- **日志**：`%LOCALAPPDATA%\brewfs\winfsp\service.err.log` 可能含路径/用户名/错误信息；限制 ACL、
  考虑轮转；`unregister-service.ps1 -RemoveLogs` 可清理。
- **挂载点清理**：`cleanup_stale_mount_point` 只 `remove_dir` 空目录/重解析点；非空普通目录不递归
  删除、报错退出。
- **多用户**：当前单实例 `brewfs/default`，Startup/AWS 环境按注册用户；同机多用户需分别注册
  实例/挂载点/`cache.root`（未实测；见 12 节）。

## 11. 限制与已知风险

- **Task Scheduler 限制**：Task Scheduler 启动的进程挂载报 `0xD0000022`（即使提权/SYSTEM），
  根因未定位；已改用 Startup 方案（6.3）。
- **盘符不支持**：service 子进程（session 0）盘符挂载失败（`0xD0000022`）；仅目录挂载点。
- **Startup 方案**：登录时由普通用户运行；若用户 Start Menu/Startup 被策略禁用、或 `launchctl`
  不可用，自启失效；非登录（开机未登录）不挂载。
- **启动失败退避**：10 s sleep 后返回错误，永久性失败会每 ~10 s 重试；无自动禁用。
- **`Security` 默认 `WD`** 较宽；`RunAs=.` + Startup 需要它，生产按环境权衡。
- **多用户/多实例** 未实测；当前脚本单实例 `brewfs/default`。
- **身份/RBAC**：当前测试机 legacy root；users.yaml + Startup 用户环境（`BREWFS_WINFSP_USERS_FILE`/
  `TOKEN`）注入方式需配置；`AWS_*` 用户环境为明文。
- `status` 后端健康探测仅元数据后端；S3/数据后端探测未提供。
- 当前注册实例（PID 28152）运行在真实卷上；切换卷用 `unregister-service.ps1` → `register-service.ps1`（5.3）。

## 12. 剩余未决/待确认

1. **Task Scheduler `0xD0000022` 根因**：whoami 各项一致仍失败；当前通过 Startup 规避；若后续需
   ONSTART/服务化再排查。
2. **多用户/多实例**：每用户独立 Startup 条目/实例名/挂载点/`cache.root`；`users.yaml` 与
   `BREWFS_WINFSP_USERS_FILE`/`TOKEN` 如何注入服务进程（用户/机器环境变量或配置）；未实测。
3. **盘符挂载**：service 模式不支持；是否需要/可行（session 0 的 `DefineDosDevice` 限制）待评估；
   当前需求用目录挂载满足。
4. **`-Security` 收窄 vs Startup**：默认 `WD` 便于普通用户启停；若收窄为 SY/BA，需要提权启动
   方案（与 Startup 冲突）。
5. **启动失败退避**：10 s 固定；是否加最大重试/自动禁用/事件日志待定。
6. **注销/重新登录 Startup 自启的端到端验收**：Startup 条目已就位、等价链路已测；完整登录周期
   待补。
7. **凭据安全**：`AWS_*` 写入用户环境变量明文；后续可改用受限配置/凭据管理器。
8. **上传监控/取消的 P2**：`commit_before_upload` 跨客户端语义仍待完善（见
   [winfsp-upload-monitor.md](winfsp-upload-monitor.md) 8.3）。

## 13. 参考资料

- WinFsp 2.1 源码（本机 WSL 副本 `/var/tmp/winfsp-src`）：
  - `src/dll/launch.c`：注册表键与值读取；
  - `src/launcher/launcher.c`：实例创建、`RunAs`/`LogonCreateProcess`（session 0）、
    `Recovery` 重启（`SvcInstanceRelease`）、`Security` SDDL、`Stderr`、`JobControl`、
    `SvcInstanceStop`/`KillProcess`；
  - `src/launcher/launchctl.c`：`start`/`startWithSecret`/`stop`/`info`/`list` 命令；
  - `doc/WinFsp-Registry-Settings.md`、`doc/WinFsp-Service-Architecture.asciidoc`：注册表值、
    `RunAs`/`Security`/`Recovery` 说明。
- `winfsp` crate 0.13.2 `src/service.rs`：`FileSystemServiceBuilder`、`start`/`stop`/`join`、
  `FspServiceAllowConsoleMode`、Drop 顺序。
- 本仓库：
  - `src/winfsp/service.rs`：`run_service`、`SERVICE_NAME="brewfs"`、start/stop 回调、启动失败 10 s 退避；
  - `src/winfsp/mod.rs`：`MountedVolume`/`MountedWinFs::shutdown`、`cleanup_stale_mount_point`、
    `upload monitor ready` 日志；`src/winfsp/setup.rs`：`prepare_mount`/`start_service_from_config`；
  - `src/bin/brewfs-winfsp.rs`：`mount`/`service`/`status`/`cancel` 子命令；
  - `deploy/winfsp/register-service.ps1`、`deploy/winfsp/unregister-service.ps1`。
- 实测记录（工作区，未入库）：`_scratch/service-test.txt`、`_scratch/p1run-3-result.txt` 等；
  服务日志位于 `%LOCALAPPDATA%\brewfs\winfsp\service.err.log`。
- 相关测试/日志：`%LOCALAPPDATA%\brewfs\winfsp\<pid>.json`（实例记录）、
  `%LOCALAPPDATA%\brewfs\winfsp\service.err.log`（服务日志）。

## 14. 相关文档

- [winfsp.md](winfsp.md)：WinFsp 架构、功能、性能与已知限制。
- [winfsp-handoff.md](winfsp-handoff.md)：交接总览、环境、测试结果与 G1–G5 最终状态。
- [winfsp-upload-monitor.md](winfsp-upload-monitor.md)：上传监控/取消；`status` 字段、控制通道
  233 修复、P1 取消实测、`service` 挂载下的状态/取消。
- [winfsp-auth.md](winfsp-auth.md)、[multitenancy.md](multitenancy.md)：身份映射、POSIX 权限与
  RBAC、多用户隔离。
- [central-cache.md](central-cache.md)：中央 S3 读缓存与缓存失效。
