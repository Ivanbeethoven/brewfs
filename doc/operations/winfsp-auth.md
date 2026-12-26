# Windows WinFsp 多用户与权限（简单版）

[WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp)

> 日期：2026-12-14　分支：`feature/winfsp`
> 目标：在不引入复杂认证系统的前提下，让多个 Windows 用户各自以独立的 BrewFS/POSIX 身份挂载同一个卷，并由 BrewFS 执行 POSIX 文件权限检查。

## 1. 设计（简单但真实）

- **认证（Authentication）**：交给 Windows。`brewfs-winfsp.exe` 运行在某个 Windows 登录用户的
  token 下（交互式登录或计划任务/服务按用户启动），因此进程身份即 Windows 用户。
- **授权（Authorization）**：一份 YAML 用户映射文件把 Windows 账户映射到 BrewFS 的
  `(uid, gid, groups)`；未在文件中的账户、或 token 不匹配的账户，**挂载直接失败**。
- **文件权限（Authorization at FS layer）**：`FileSystemConfig.enforce_permissions = true` 且
  `caller` 使用映射出的 POSIX 身份；BrewFS VFS 用它检查 open/read/write/create/mkdir/rename/
  unlink/setattr 等权限。POSIX 属主/权限位保存在 BrewFS 元数据中。
- **每个 Windows 用户一个 adapter 进程**：由于 WinFsp 回调里不携带每个请求的 Windows SID，
  最简单可靠的方式是"每个登录用户/会话跑一个 `brewfs-winfsp.exe`"。适配器在挂载时解析一次身份并
  固定用于该进程的所有回调。不要多个用户共享一个挂载进程。
- **权限管理**：POSIX mode / owner / group 由管理员通过现有 BrewFS 工具（例如 Linux FUSE 客户端
  的 `chmod/chown`）维护；Windows 侧实时按权限执行。Windows 的只读属性会映射到属主写位
  （`FILE_ATTRIBUTE_READONLY` ↔ 去掉/恢复 `0o222` 的属主写权限）。
- **角色（RBAC）**：users 文件可选 `roles` 段，把角色名映射到能力集合
  （`read` / `write` / `create` / `delete` / `rename` / `trash`，`admin` 代表全部），每个用户通过
  `role` 字段绑定一个角色。适配器在 WinFsp 回调层按角色能力做粗粒度拦截（例如 viewer 不能
  create/write/delete/rename），BrewFS VFS 仍继续做文件级 POSIX 权限检查。`admin` 角色只是
  **绕过能力门禁**，并不会绕过 POSIX 文件权限；需要平台管理员时把该用户映射到 `uid: 0`。
- **回退**：不配置 `BREWFS_WINFSP_USERS_FILE` 时保持历史行为（所有请求按 `uid=0/gid=0` root 执行），
  用于兼容旧测试；生产多用户部署应始终配置 users 文件。若 users 文件**没有** `roles` 段，
  所有映射用户默认拥有全部能力（兼容第一版 users 文件）；一旦定义了 `roles`，每个用户必须
  指定一个已定义的角色，否则挂载失败。

## 2. 用户映射与角色文件

示例：`deploy/winfsp/users.yaml.example`

```yaml
roles:
  viewer:
    permissions: [read]
  editor:
    permissions: [read, write, create, rename]
  maintainer:
    permissions: [read, write, create, rename, delete]
  admin:
    permissions: [admin]          # 等价于 read+write+create+delete+rename+trash

users:
  alice:                          # 对应 Windows 用户名（大小写不敏感；可写 DOMAIN\alice）
    uid: 1001
    gid: 1001
    groups: [1001, 100, 200]
    role: editor
    token: "alice-token"          # 可选；设置后必须提供 BREWFS_WINFSP_TOKEN
  bob:
    uid: 1002
    gid: 1002
    groups: [1002, 100]
    role: viewer
    token: "bob-token"
```

- **能力语义**：

| 能力 | 允许的操作 |
|---|---|
| `read` | 读取文件、列目录、打开句柄（所有角色都应有） |
| `write` | 写入、截断、覆盖已有文件，修改属性与时间，在 Redis 卷上按属主权限设置显式 DACL |
| `create` | 创建文件/目录 |
| `delete` | 删除文件/目录，取消上传 |
| `rename` | 重命名/移动 |
| `trash` | 查看、恢复整个卷的[回收站](trash-gc.md)，仅应授予受信任的管理员 |
| `admin` / `all` / `*` | 以上全部 |

回收站管理命令按挂载实例的能力授权，不按文件属主过滤。未配置角色时的默认全部权限也包括此能力。

- 能力在 WinFsp 回调入口检查（`open/read_directory/read` 需 `read`，`create` 需 `create`，
  `write/set_file_size/overwrite/set_basic_info` 需 `write`，`rename` 需 `rename`，
  `set_delete`/cleanup 删除需 `delete`）；拒绝时返回 `STATUS_ACCESS_DENIED`。
- 角色同时受 POSIX 权限约束：例如 editor 角色用户在 mode `0644` 的 root 文件上仍不能写。
- Windows 用户解析顺序：`BREWFS_WINFSP_USER` → `USERDOMAIN\USERNAME` / `USERNAME`；
  匹配时同时接受完整 `DOMAIN\user` 与短用户名，大小写不敏感。
- `groups` 自动补齐主 `gid`；若未写 `groups`，则至少包含主 `gid`。
- `token` 是简单的共享口令（明文存放在 YAML）；适合实验/内网，生产建议：
  - 通过 Windows ACL 限制 users 文件只对管理员/服务账户可读；
  - 或用更安全的凭据来源（Windows 凭据管理器、Hashicorp Vault、Azure Key Vault 等）替换
    环境变量 token。
- 管理员也可用环境变量直接指定身份（用于调试、自动化测试），此时能力为全部：

| 环境变量 | 说明 |
|---|---|
| `BREWFS_WINFSP_USERS_FILE` | YAML 用户/角色映射文件路径；未设置则使用 legacy root |
| `BREWFS_WINFSP_USER` | 覆盖当前 Windows 用户名解析（测试用） |
| `BREWFS_WINFSP_TOKEN` | 当用户条目配置了 `token` 时必须匹配 |
| `BREWFS_WINFSP_UID` / `BREWFS_WINFSP_GID` / `BREWFS_WINFSP_GROUPS` | 直接指定 POSIX 身份（优先于 users 文件；逗号分隔 groups），能力为全部 |

## 3. 使用

```powershell
$env:AWS_ACCESS_KEY_ID = "..."
$env:AWS_SECRET_ACCESS_KEY = "..."
$env:AWS_REGION = "us-east-1"
$env:AWS_EC2_METADATA_DISABLED = "true"

$env:BREWFS_WINFSP_USERS_FILE = "C:\ProgramData\brewfs\users.yaml"
$env:BREWFS_WINFSP_USER = "alice"          # 可选；默认取 Windows 登录用户
$env:BREWFS_WINFSP_TOKEN = "alice-token"   # 若 users.yaml 中设置了 token

brewfs-winfsp.exe mount Z: `
  --data-backend s3 --s3-bucket brewfs-data --s3-endpoint http://cache-node:9002 `
  --s3-force-path-style true --s3-disable-payload-checksum true `
  --meta-backend redis --meta-url redis://meta-server:6379/0
```

启动时 stderr 会打印映射结果，例如：

```
[brewfs-winfsp] Windows user 'alice' mapped to users.yaml entry 'alice': uid=1001 gid=1001 groups=[1001, 100, 200]
```

挂载失败示例：

```
Error: Windows user 'mallory' is not authorized: no matching entry in 'C:\ProgramData\brewfs\users.yaml'
Error: authentication failed for Windows user 'bob': invalid or missing BREWFS_WINFSP_TOKEN
```

## 4. 实测结果（Windows WinFsp + S3 后端）

测试卷准备：Linux FUSE 以 root 创建 `/shared`（`0777`）及以下文件：

| 文件 | 属主:组 | mode | 预期 |
|---|---|---|---|
| `team.txt` | 1001:100 | 0640 | alice(owner) 和 bob(组 100) 可读；carol 不可 |
| `alice-private.txt` | 1001:1001 | 0600 | 仅 alice 可读 |
| `admin-secret.txt` | 0:0 | 0600 | 非 root 不可读 |
| `public.txt` | 0:0 | 0644 | 所有人可读，仅 root 可写 |

挂载为 alice（uid 1001, groups [1001,100,200]）：

| 操作 | 结果 |
|---|---|
| 读 `team.txt` / `alice-private.txt` / `public.txt` | ✅ 成功，内容正确 |
| 读 `admin-secret.txt` | ✅ Access denied |
| 写 `public.txt` | ✅ 拒绝（root 所有，0644） |
| 在 `/shared` 创建 `alice-new.txt` | ✅ 成功，属主变为 `1001:1001` |

挂载为 bob（uid 1002, groups [1002,100]）：

| 操作 | 结果 |
|---|---|
| 读 `team.txt`（组可读） / `public.txt` | ✅ 成功 |
| 读 `alice-private.txt` / `admin-secret.txt` | ✅ 拒绝 |
| 写 `team.txt` / `public.txt` | ✅ 拒绝 |
| 创建 `bob-new.txt` | ✅ 成功，属主为 `1002:1002` |

认证失败：

| 场景 | 结果 |
|---|---|
| `BREWFS_WINFSP_USER=mallory`（不在 users.yaml） | ✅ 挂载失败：`not authorized` |
| bob + 错误 `BREWFS_WINFSP_TOKEN` | ✅ 挂载失败：`authentication failed` |

使用 Linux FUSE 挂载同一卷检查属主，`ls -lan` 结果确认 `alice-new.txt` 为 `1001:1001`、
`bob-new.txt` 为 `1002:1002`，权限位均由 BrewFS 元数据保存。

### 4.1 角色能力端到端验证（2026-12-15，Windows WinFsp + RustFS）

在管理员权限会话中，以四个独立 Windows 客户端同时挂载同一 RustFS/Redis 共享卷：
alice(editor, Y:)、bob(viewer, X:)、carol(maintainer, W:)、dave(maintainer, V:)。
挂载日志确认权限掩码为 alice `0x17`、bob `0x1`、carol `0x1f`、dave `0x1f`。

读取矩阵（CAP_DAC + RBAC 共同生效）：

| 用户/角色 | public.txt | team.txt (1001:100, 0640) | alice-private.txt (1001:1001, 0600) | root-secret.txt (0:0, 0600) |
|---|---|---|---|---|
| alice/editor | 可读 | 可读 | 可读 | 拒绝 |
| bob/viewer | 可读 | 可读（group 100） | 拒绝 | 拒绝 |
| carol/maintainer | 可读 | 拒绝（非 group 100） | 拒绝 | 拒绝 |
| dave/maintainer | 可读 | 可读（group 100） | 拒绝 | 拒绝 |

写入/创建/改名/删除矩阵（`world-writable.txt` 为 0666，隔离 POSIX mode；`/shared` 为 0777）：

| 用户/角色 | 写 0666 文件 | 创建文件 | 改名（自己创建的文件） | 删除（自己创建的文件） | 创建目录 |
|---|---|---|---|---|---|
| alice/editor | 成功 | 成功 | 成功 | 拒绝（无 DELETE 能力） | 成功 |
| bob/viewer | 拒绝 | 拒绝 | 拒绝（对 carol 准备的文件） | 拒绝（对 carol 准备的文件） | 拒绝 |
| carol/maintainer | 成功 | 成功 | 成功 | 成功 | 成功 |
| dave/maintainer | 成功 | 成功 | 成功 | 成功 | 成功 |

认证失败同样已验证：未在 users.yaml 中的 mallory 挂载失败（`not authorized`），
alice 使用错误 token 挂载失败（`authentication failed`）。
以上测试在属性打开访问修复后重新执行，结果不变；RBAC 能力检查与 POSIX 权限仍是独立的两层，
角色能力不能绕过文件 mode/owner 检查。

## 5. 局限与后续

- 身份是**进程级**：不支持同一挂载进程内多个 Windows 用户的区分；需要每用户一个挂载（推荐）。
- Windows ACL 与 POSIX mode 不自动转换。Windows 的只读属性映射属主写位。
  Redis 挂载上显式 DACL 随 inode 持久化，由 WinFsp 对新打开的句柄执行访问检查。
  设置 DACL 需要 `WRITE_DAC`、角色的 `write` 能力以及对应的 POSIX 属主或 root 身份。
  移除自身的 `WRITE_DAC` 可能导致无法再次编辑，请先在临时文件中验证规则并备份。
  已打开句柄保留原先获得的访问权。跨客户端改权时建议沿用持久 DACL 默认的零秒安全描述符缓存。
  详情见 [WinFsp 权限范围与验收脚本](winfsp.md)。
- 没有 Windows 侧 `chmod/chown` 命令；权限管理目前通过 Linux FUSE/管理员工具完成。
  若需要 Windows 侧管理，可后续加一个基于同一后端配置的 `brewfs-winfsp chmod` 子命令。
- token 为明文共享口令；users 文件需通过 Windows ACL 保护。
- 未做服务化封装（Windows Service 按用户启动多个实例、会话注销时自动卸载）——当前是手工/脚本
  为每个用户启动一个进程。
- 未做完整的并发压力/安全审计测试；本次覆盖了读写、列目录、重命名、删除、权限拒绝、
  多客户端共享与认证失败路径。
