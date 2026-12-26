# 单服务器生产部署 · 单 Redis

一台 Linux 服务器、一个 BrewFS 普通卷，使用 Redis 7.2 以上版本。这个模式不需要 Sentinel、etcd 或 Redis 副本，已有配置不会自动切换。每个卷明确设置 `"mode": "standalone"`。数据块仍由独立的 S3 兼容存储保存。

```text
Windows 挂载、会话、后台 GC 和锁查询
          │ 受控隧道
          ▼
   16379 会话转发器（推荐） → 6380 单网关 → 6379 本机 Redis → 持久盘 AOF
                                             │
                                备份进程读取全实例 RDB
                                             ▼
                                  加密归档到独立存储
```

| 需要决定的事项 | 做法 |
| --- | --- |
| 多人共用一台服务器 | 同一信任域可在一个卷内预建个人目录，用 [Windows 子树挂载](windows-client.md#config) 分配不同视图。子树视图无法隔离持有整卷凭据的客户端 |
| 接入点 | 日常挂载推荐连接 16379，转发器和网关同机。追求更低延迟且可以接受网关重启后重新连接时，可省去转发器，所有挂载统一指向 6380 |
| 持久性 | 每次写入执行 AOF 同步并核对本地提交记录。不能只依靠定时备份。使用支持断电保护、正确实现 fsync 的本机持久盘 |
| 故障边界 | systemd 可以重启进程，主机关机期间无服务。磁盘或整机损坏需要异机备份、独立对象版本和恢复演练 |
| 迁移 | 新空卷与既有普通卷的登记步骤不同。已有 Sentinel 或双网关见证的卷不能直接更改模式，继续按[原部署手册](redis-deployment.md)运行，另行规划离线迁移 |

## 1. 预备服务器和权限

以下命令从仓库根目录执行，使用管理员权限，示例卷为 `personal-1001`。准备 Python 3.11+、同版本的 `redis-server`、`redis-cli` 和 `redis-check-rdb`、GnuPG、systemd。S3 备份需要支持 `--aws-sigv4` 的 curl。确认 Redis 工具在 systemd 的 PATH 中，6379、6380、16379 未被占用。不要在已有数据库或旧网关的数据目录里试装。

```bash
redis-server --version
redis-cli --version
python3 --version
install -d -m 0755 /opt/brewfs/redis /etc/brewfs/redis/keys /etc/brewfs/relay
install -m 0644 deploy/redis/{node,gateway,gateway_quorum,ha_common,archive}.py /opt/brewfs/redis/
install -m 0644 deploy/redis/standalone.example.json /etc/brewfs/redis/personal-1001.json
install -m 0644 deploy/redis/standalone-relay.example.json /etc/brewfs/relay/personal-1001.json
install -m 0644 deploy/redis/brewfs-{standalone,standalone-gateway,relay}@.service /etc/systemd/system/
install -m 0644 deploy/redis/brewfs-{archive,nightly}@.{service,timer} /etc/systemd/system/
systemctl daemon-reload
```

配置文件只放密钥路径。用服务账户隔离不同进程。下面的账户、组和密钥创建只在首次安装执行。备份盘示例挂载点为 `/srv/brewfs-backup`，先确认该盘在主机故障时仍可恢复。示例使用 Linux 本机权限，网络盘按实际身份映射授权。

```bash
set -eu
for role in data gateway relay backup; do
  id "brewfs-$role" >/dev/null 2>&1 || useradd --system --user-group --no-create-home --shell /usr/sbin/nologin "brewfs-$role"
done
groupadd -f brewfs-redis-readers
groupadd -f brewfs-client-readers
for role in data gateway backup; do usermod -aG brewfs-redis-readers "brewfs-$role"; done
for role in gateway relay; do usermod -aG brewfs-client-readers "brewfs-$role"; done
install -d -o brewfs-data -g brewfs-data -m 0700 /var/lib/brewfs/data/personal-1001
install -d -o brewfs-gateway -g brewfs-gateway -m 0700 /var/lib/brewfs/redis/personal-1001
install -d -o brewfs-backup -g brewfs-backup -m 0700 /var/lib/brewfs/archive/personal-1001
mountpoint -q /srv/brewfs-backup
install -d -o brewfs-backup -g brewfs-backup -m 0700 /srv/brewfs-backup/personal-1001/{frequent,nightly}
python3 - <<'PY'
import os, secrets, shutil
from pathlib import Path
os.umask(0o077)
for name, group in [("redis", "brewfs-redis-readers"), ("client", "brewfs-client-readers"),
                    ("archives", "brewfs-backup"), ("signing", "brewfs-backup")]:
    path = Path("/etc/brewfs/redis/keys") / name
    with path.open("x") as stream:
        stream.write(secrets.token_hex(32) + "\n")
    shutil.chown(path, group=group)
    path.chmod(0o640)
PY
```

密钥创建遇到已有文件会中止。按受控流程备份密钥，丢失加密或签名密钥将影响恢复。客户端仅接收本卷入口口令和必要的对象存储权限。备份服务访问本机 Redis 的管理口令应严格受限。

检查[卷配置](../../deploy/redis/standalone.example.json)与[转发配置](../../deploy/redis/standalone-relay.example.json)。`nodes` 只允许一个 IPv4 回环地址。两份配置的卷名、数据库号、客户端口令和网关地址必须匹配。每实例部署一个卷，数据库号只用于选库，全实例一起备份。设置内存上限，预留 RDB 快照和 AOF 重写期间的写时复制空间、文件系统缓存和系统内存。目录、地址、服务模板和远端桶要同步调整。

## 2. 首次登记与自启动

### 新空卷

仅限新建的空目录。第一次以前台方式启动 Redis，等到显示已接受连接，再用 Ctrl+C 正常停止。此时已生成 `redis.conf` 和多段 AOF 清单。日常启动走 systemd，永远不加 `--bootstrap`。

```bash
sudo -u brewfs-data /usr/bin/python3 /opt/brewfs/redis/node.py \
  /etc/brewfs/redis/personal-1001.json nodes 0 /var/lib/brewfs/data/personal-1001 --bootstrap
```

```bash
systemctl enable --now brewfs-standalone@personal-1001.service
systemctl status brewfs-standalone@personal-1001.service --no-pager
sudo -u brewfs-gateway /usr/bin/python3 /opt/brewfs/redis/gateway.py \
  /etc/brewfs/redis/personal-1001.json --init
```

### 接管已有、未登记的普通卷

先备份元数据和对象版本，排空上传、卸载所有客户端并隔离旧写者。保留已验证的 Redis 实例与服务管理方式，禁止对原目录执行上述空卷步骤。若使用外部 Redis 服务，调整网关单元的 `Wants` 与 `After` 指向该服务，避免额外启动空实例。确认仅监听本机、角色为主库、开启 AOF、`appendfsync always`、`no-appendfsync-on-rewrite no`、`aof-load-truncated no`、`stop-writes-on-bgsave-error yes`、`maxmemory-policy noeviction` 和 `min-replicas-to-write 0`。核对选定 DB 的根 inode `i1`、无活动会话、无旧提交标记。用受控管理员连接查询 `INFO server` 并核对本次运行的 `run_id`。

```bash
read -r -p '已核对的 Redis run_id ' run_id
sudo -u brewfs-gateway /usr/bin/python3 /opt/brewfs/redis/gateway.py \
  /etc/brewfs/redis/personal-1001.json --adopt "$run_id"
```

### 常规启动与接入

```bash
systemctl enable --now brewfs-standalone-gateway@personal-1001.service
systemctl enable --now brewfs-relay@personal-1001.service
redis-cli -2 -h 127.0.0.1 -p 16379 --askpass -n 0 PING
journalctl -u brewfs-standalone-gateway@personal-1001.service -n 30 --no-pager
```

使用入口口令。收到 PONG 后再通过[双挂载检查](#checks)验收。将 Windows 的 `meta.redis.url` 通过受控加密隧道指向入口，包含正确的数据库号。禁止普通客户端连接 6379。网关只面向受管 BrewFS 客户端。不要把明文 Redis 端口公开到外网。

## 3. 写入、锁与异常重启

- 单个网关按卷串行处理变更。只读请求不发布本地提交记录。提交标记和写命令在 Redis 事务中执行，网关要求 `WAITAOF 1 0 2500` 确认本机落盘，随后同步 `state/witness.json` 才向客户端确认成功。
- 每次更新提交记录时同时预留下一次变更的随机标记，减少一次单独的持久化操作。重连时只认可上次确认值或唯一预留值。未知结果的变更不会自动重放。客户端仍可能看到 I/O 错误，需要保留本机副本并核实文件版本。
- 网关识别当前版本的单条文件属性查询脚本，使用 Redis 的 `EVALSHA_RO` 执行，避免只读查询触发提交和同步写盘。脚本标识变化、其他脚本和事务仍走完整的写入确认。升级时运行回归测试核对脚本标识。
- 会话转发器保持下游连接，网关重启后重新认证并选库，避免把新请求送到已经关闭的旧连接。转发器自身、隧道或客户端重启仍可能断线。每条元数据请求会多一次本机转发，部署前在目标磁盘上验证并发写入和 P99。
- 网关和转发器在发送写入前检查下游连接。等待恢复时若已观察到断开，就放弃尚未发送的变更。应用超时不一定已经关闭 TCP 连接。已经发出的请求仍可能完成，不能仅凭超时判断结果。
- 写锁保存在 Redis。持有锁的会话不会只因心跳超时就被回收。持锁客户端崩溃时先隔离原进程、保护未提交内容，再按[遗留锁流程](redis-deployment.md#failover)处理。不能将超时当成解锁。
- 进程异常退出后由 systemd 重启。正常重启无需登记。若缺少 AOF 清单、加载失败、持久化配置异常、提交标记不匹配或见证丢失，应保持停写，保留现场并检查挂载盘、磁盘健康和日志。禁止清空目录、删除见证、强制截断 AOF 或重复执行初始化。修复后核实启动频率限制和服务状态。

## 4. 定时备份和恢复

两种归档继续共用 `archive_state/archive.lock`。单机模式下从当前 Redis 进程直接导出全实例 RDB，检查进程身份、卷标记和持久化状态。已有快照或 AOF 重写进行中时任务会失败，由定时服务重试。导出会消耗内存、CPU 和磁盘带宽。大实例先试一次低峰备份，再决定是否同时启用两种定时器。

| 定时器 | 时间 | 独立成功标记 |
| --- | --- | --- |
| `brewfs-archive@` | 每半小时 | `archive_state/last-archive.json` |
| `brewfs-nightly@` | 北京时间 00:15，最多错峰一分钟 | `archive_state/last-nightly.json` |

使用挂载盘时给两个备份服务都加上挂载依赖，避免备份盘脱挂时意外写入系统盘。使用独立 S3 存储时按[夜间配置](redis-gateway-ha.md#nightly)替换两个目标并用不同前缀，无需下面的挂载依赖。

```bash
for job in archive nightly; do
  unit="brewfs-$job@personal-1001.service"
  install -d -m 0755 "/etc/systemd/system/$unit.d"
  printf '%s\n' '[Unit]' 'RequiresMountsFor=/srv/brewfs-backup' 'AssertPathIsMountPoint=/srv/brewfs-backup' > "/etc/systemd/system/$unit.d/backup.conf"
done
systemctl daemon-reload
systemctl start brewfs-archive@personal-1001.service
systemctl start brewfs-nightly@personal-1001.service
systemctl show brewfs-{archive,nightly}@personal-1001.service -p Result -p ExecMainStatus
```

先核对成功标记、两份远端对象及归档 ID。使用独立目录和不存在的文件名进行恢复。恢复时自动校验签名、密文和明文摘要、RDB 格式。普通归档省略 `--nightly` 并使用对应的 ID。

```bash
install -d -o brewfs-backup -g brewfs-backup -m 0700 /srv/restore/personal-1001
read -r -p '夜间归档 ID ' archive_id
sudo -u brewfs-backup /usr/bin/python3 /opt/brewfs/redis/archive.py \
  /etc/brewfs/redis/personal-1001.json --nightly --restore "$archive_id" \
  --output /srv/restore/personal-1001/check.rdb
```

按[隔离恢复步骤](redis-deployment.md#restore)加载到独立 Redis，使用复制出来的对应版本数据桶和空客户端缓存核验文件、权限、锁和分配计数器。历史 RDB 无法直接替换线上 AOF，也不能用当前见证承认旧数据。回到旧时点后的生产切换需要独立的离线重建和确认。归档不包含对象桶、网关见证、密钥和客户端未上传的数据。单独保护这些材料，定期演练。服务不自动清除旧归档。

```bash
systemctl enable --now brewfs-archive@personal-1001.timer brewfs-nightly@personal-1001.timer
systemctl list-timers 'brewfs-*@personal-1001.timer'
```

监控 AOF 写入状态、快照状态、磁盘余量、服务重启次数和两份标记的新鲜度。建议半小时任务超过 45 分钟、夜间任务超过 25 小时未成功时告警。

<a id="checks"></a>
## 5. 交付检查

在隔离机器上从仓库根目录执行。只会使用本机临时进程、回环地址和临时目录。

```bash
python3 deploy/redis/test_standalone.py -v
```

另用两个不同缓存的 Windows 测试盘执行[双挂载脚本](../../deploy/redis/test-winfsp.ps1)。将两个回调分别绑定到隔离测试服务的中断和重启确认。依次验证 Redis 退出、网关退出、两者同时退出、持锁文件重写和关闭交接。重启期间另一端应保持只读或收到共享冲突，出现 I/O 错误也不能允许第二个写者。最后从独立备份恢复并逐个比对文件哈希。不要在生产卷上做故障注入。
