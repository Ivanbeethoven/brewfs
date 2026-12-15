# BrewFS 多租户与 RBAC 设计（简单版）

> 日期：2026-12-15　分支：`feature/winfsp`
> 目标：用尽量少的组件支持"多个用户凭据 + 角色权限 + 租户隔离"，同时明确安全边界。

## 1. 概念模型

```
租户 Tenant
 ├── 卷 Volume × N          （独立 S3 bucket/prefix + 独立 Redis DB/命名空间）
 │    ├── 用户 User × N     （Windows 账户 -> POSIX uid/gid/groups）
 │    │    └── 角色 Role    （能力集合：read/write/create/delete/rename + POSIX mode）
 │    └── 适配器进程 × N    （每个 Windows 用户/会话一个 brewfs-winfsp.exe）
 └── 权限策略 users.yaml    （每租户/每主机一份，受 Windows ACL 保护）
```

- **租户隔离**：不同租户使用不同的对象存储 bucket（或 prefix）、不同的元数据 DB/命名空间，
  以及不同的 S3 access key。不要在同一 bucket 内仅靠文件名做租户隔离。
- **用户**：一个 Windows 账户对应一个 BrewFS `uid/gid/groups`（POSIX 身份）。
- **角色**：一组能力（operation capabilities），在 WinFsp 适配器入口强制执行。
- **文件级权限**：仍由 BrewFS/POSIX 的 owner/group/world mode 决定；角色能力不能绕过它。
- **凭证**：Windows 登录态是主认证；可选共享 `token` 作为第二凭证（`BREWFS_WINFSP_TOKEN`）。

## 2. 认证与凭证

| 机制 | 说明 |
|---|---|
| Windows 登录 | `brewfs-winfsp.exe` 以登录用户 token 运行；挂载身份即该 Windows 用户（每用户独立进程） |
| users.yaml | 账户 -> uid/gid/groups/role/token；未列入的账户**拒绝挂载** |
| token（可选） | 用户条目设置 `token` 后，挂载必须提供相同 `BREWFS_WINFSP_TOKEN`；不匹配则失败 |
| 调试覆盖 | `BREWFS_WINFSP_UID/GID/GROUPS`（能力=全部）、`BREWFS_WINFSP_USER`、`BREWFS_WINFSP_TOKEN` |
| 凭据轮换 | users.yaml 中轮换 token 即可；**旧 token 立即失效**（重新挂载后生效） |
| 凭据存储 | users.yaml 通过 Windows ACL 仅允许管理员/服务账户读取；生产可替换为凭据库/密钥管理 |

> 当前 token 是明文字符串，适合内网实验；生产建议改为哈希（例如
> `token_sha256`）或对接企业 IdP/凭据管理。Windows 密码不会写入 users.yaml。

## 3. RBAC：角色与能力

```yaml
roles:
  viewer:      { permissions: [read] }
  editor:      { permissions: [read, write, create, rename] }
  maintainer:  { permissions: [read, write, create, rename, delete] }
  admin:       { permissions: [admin] }   # admin = read+write+create+delete+rename
users:
  alice: { uid: 1001, gid: 1001, groups: [1001,100], role: editor, token: "..." }
  bob:   { uid: 1002, gid: 1002, groups: [1002,100], role: viewer, token: "..." }
```

| 能力 | 覆盖的 WinFsp 操作 |
|---|---|
| `read` | open（读句柄/目录）、read、read_directory |
| `write` | write、set_file_size、overwrite、set_basic_info |
| `create` | create（文件/目录） |
| `delete` | set_delete、cleanup 删除 |
| `rename` | rename |
| `admin`/`all`/`*` | 以上全部 |

- 能力检查在 WinFsp 回调入口进行，失败返回 `STATUS_ACCESS_DENIED`。
- POSIX 检查在 BrewFS VFS 中继续执行；两者是 AND 关系。
- `admin` 只跳过能力门禁，不跳过 POSIX；要成为平台管理员请映射 `uid: 0 / gid: 0`。
- 角色固定在该挂载进程的生命周期内；修改 users.yaml 后需重新挂载。
- 若 users.yaml 没有 `roles` 段，所有映射用户默认 ALL（向后兼容第一版）；
  一旦定义了 `roles`，用户必须填写有效角色，否则挂载失败。

### 3.1 细化的文件级权限

POSIX 权限（owner/group/other）通过 Linux FUSE 客户端或管理员工具的 `chmod/chown` 维护：

```bash
# Linux FUSE 管理挂载（例如以 root 挂载）
chown 1001:100 /mnt/shared/team.txt
chmod 0640 /mnt/shared/team.txt
chown 1001:1001 /mnt/shared/alice-private.txt
chmod 0600 /mnt/shared/alice-private.txt
```

Windows 适配器还实现了只读属性 ↔ 属主写位的映射；完整 ACL/SID 映射暂未实现。

## 4. 租户隔离与缓存失效

| 资源 | 隔离方式 | 卷删除/重建时 |
|---|---|---|
| 元数据 | 每租户/卷独立 Redis DB（或表/命名空间） | 清空该 DB；不与其他租户共享 |
| 对象 | 每租户/卷独立 bucket（或 prefix），bucket 名不复用 | 删除 bucket 并用新名字重建，或清空对象 |
| 中央 S3 缓存 | nginx cache key 含 S3 access key id + bucket/URI | **轮换 access key**（或换 bucket）后旧条目自动不可达；也可用 `deploy/s3-cache/purge.sh` 手动清 |
| 客户端本地缓存 | `cache.root` 按租户/卷/用户隔离 | 删除对应 `cache.root`（中央缓存无法清它） |
| WinFsp 挂载 | 每 Windows 用户一个进程 | 重新挂载（旧进程退出后 token/角色配置重载） |

推荐生产规则：

1. 每个租户/卷独立 S3 access key；重建卷时生成新 access key（自动缓存失效）。
2. 每个租户/卷独立 bucket 且不复用 bucket 名（即使凭证未轮换也不会撞 key）。
3. users.yaml 按主机/租户下发，权限仅管理员可读；token 定期轮换。
4. 客户端 `cache.root` 增加租户/卷名，避免本地缓存跨卷污染。

## 5. 安全边界（必须明确）

- 我们是 **客户端适配器层的 RBAC**：角色能力在 Windows 进程里判断，users.yaml 由本机 ACL 保护。
  它主要解决"多个正常用户看到不同能力/不同 POSIX 身份"，**不能抵御能控制本机进程或
  直接持有 Redis/S3 凭据的恶意用户**。
- BrewFS flat 卷没有服务端 RBAC/多租户策略引擎；要做到强隔离，必须：
  - 不同租户绝不共享 Redis/S3 凭据；
  - 对 S3/Redis 使用网络 ACL，只暴露给受控客户端/网关；
  - 如需服务端强制鉴权，应在 Linux 侧增加一个网关/RPC 层（暂未实现）。
- 身份是**进程级**：WinFsp 回调不带每请求 Windows SID；推荐每用户/会话一个适配器进程。
  不要用一个挂载进程给多个 Windows 用户共享。
- Windows ACL / SID 与 POSIX mode 尚未双向映射；ACL 继承/拒绝 ACE 不支持。
- token 为明文；生产应换哈希/短时凭证。

## 6. 角色能力测试矩阵（2026-12-15 已补测）

在管理员权限会话中，以四个独立 Windows WinFsp 客户端同时挂载同一 RustFS/Redis 共享卷：
alice/editor（Y:）、bob/viewer（X:）、carol/maintainer（W:）、dave/maintainer（V:）。
挂载日志确认权限掩码为 alice `0x17`、bob `0x1`、carol `0x1f`、dave `0x1f`。

| 用户/角色 | 目录列举/读 | 创建文件 | 写已有 0666 文件 | 重命名 | 删除 | 创建目录 |
|---|---|---|---|---|---|---|
| bob / viewer | ✅（public/team 可读；private/root-secret 因 POSIX 拒绝） | ❌ | ❌ | ❌（含对他人文件） | ❌ | ❌ |
| alice / editor | ✅ | ✅ | ✅ | ✅ | ❌ | ✅ |
| carol / maintainer | ✅（team.txt 因 group 不匹配被 POSIX 拒绝） | ✅ | ✅ | ✅ | ✅ | ✅ |
| dave / maintainer | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |

认证失败验证：不在 users.yaml 的 mallory 挂载失败（`not authorized`）；
alice 使用错误 token 挂载失败（`authentication failed`）。

说明：角色能力是 WinFsp 适配器层的第二道门，BrewFS POSIX 权限（owner/group/mode）仍独立检查。
以上测试在修复“打开文件属性访问必须依赖数据写权限”后重新执行，结果不变。

## 7. 后续扩展

- token 哈希（`token_sha256`）、基于 Windows SID 的自动映射；
- 每租户角色/用户文件从集中配置下发（而不是每主机手工拷贝）；
- 服务端网关 RBAC（Redis+S3 前置策略层）；
- Windows ACL/SID ↔ POSIX mode 映射；
- 账号/角色管理 CLI 或 Windows 管理控制台；
- 审计日志（谁在何时以哪个角色访问/修改了文件）。
