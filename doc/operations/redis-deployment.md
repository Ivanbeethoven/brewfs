# BrewFS 服务端部署手册 · Redis 持久化、Sentinel 切换与归档恢复

只有一台服务器时，按[单 Redis 生产部署](redis-standalone.md)启用单机持久化、文件锁、定时归档和异常重启恢复，不需要 Sentinel 或 etcd。

本文以下步骤使用三台 Redis、三台 Sentinel 和一个网关。多机自动接管可选用[双候选网关与会话转发](redis-gateway-ha.md#ha)，每天独立归档见[夜间恢复点](redis-gateway-ha.md#nightly)。

适用于 Linux 上的 [deploy/redis](../../deploy/redis/) 严格持久化方案和使用 Redis 的 BrewFS 普通卷。示例部署一个个人卷 `personal-1001`。Windows 用户侧配置见 [Windows 客户端指南](windows-client.md)。已有直连 Redis 的挂载不会自动获得这些能力。

**先选操作路径。** 空卷按第 1 至 6 节顺序部署。已有数据先读[迁移分支](#enroll)。运行中故障先看[切换与锁](#failover)。需要回到历史时点时按[隔离恢复](#restore)操作。不要在故障库上执行首次初始化。

| 要解决的问题 | 本方案提供什么 | 仍由部署方负责什么 |
| --- | --- | --- |
| Redis 进程或单机重启 | AOF、RDB、持久化节点配置。网关保存最后确认的提交标记 | 持久盘、断电保护、可靠的 fsync、容量监控和重启演练 |
| 主库不可达 | 三个 Sentinel 选主，写入口核验新主和提交标记，条件满足时自动恢复转发 | 单一入口本身的可用性、隔离失效进程、处理未知结果 |
| 操作失误或历史回退 | 定时加密整个 Redis 实例的 RDB，校验清单并离线导出 | 另存数据桶版本、保管密钥、验证联合恢复点和处置未上传的数据 |
| 两台电脑同时编辑 | 参与协议的挂载通过同一入口访问会话和文件锁 | 统一升级写客户端，保留本机草稿，人工处置崩溃进程的遗留锁 |

<a id="topology"></a>
## 1. 规划拓扑和存储

```text
受管的 Windows / Linux 挂载
  ├─ 元数据、会话、锁和 GC ── 加密通道 ── 唯一活动网关 ── 当前主库 ── 两个副本
  │                                         │               ▲
  │                                         ├─ 独立持久化见证  │
  │                                         └─ 查询三个 Sentinel ── 选主
  └─ 文件块 ── 本卷数据桶 ── 对象版本保护 / 异地副本
                                          备份任务 ── 读取健康副本 ── 独立归档桶
```

### 主机与端口

以下地址对应仓库的 [volume.example.json](../../deploy/redis/volume.example.json)。三台节点机器放在不同故障域。网关、归档任务最好使用各自的服务账户和存储。所有机器同步时钟，用 UTC 记录事件。

| 位置 | 进程及初始职责 | 持久状态 |
| --- | --- | --- |
| A · `10.55.0.11` | 索引 0，初始主库 6379、Sentinel 26379 | 各自的配置目录、数据节点的 AOF 和 RDB |
| B · `10.55.0.12` | 索引 1，初始副本 6379、Sentinel 26379 | 独立于 A |
| C · `10.55.0.13` | 索引 2，初始副本 6379、Sentinel 26379 | 独立于 A、B |
| 网关主机 | `gateway.py` 监听 `127.0.0.1:6380`，由受控隧道提供稳定地址 | `state/witness.json` 和 `gateway.lock` |
| 备份主机 | `archive.py` 由 systemd 触发 | `archive_state`、归档存储和离线密钥 |

- 允许三个数据节点相互复制、Sentinel 彼此通信并管理节点。网关与归档机需要访问全部节点的 6379 和 26379。归档机还要能通过 HTTPS 访问归档桶。客户端只访问受控入口和授权数据桶，关闭直接访问节点的路径。
- Redis 与入口使用普通 TCP。跨主机走隔离加密网络或受控隧道。网关接受 BrewFS 使用的 RESP2 命令子集，支持 Lua，只面向受管程序。不要用它隔离不互信用户的数据库权限。
- **一个卷使用一套数据节点、独立的数据桶和一个活动网关。** 一个用户在多台电脑挂同一卷时，各自使用独立缓存。共享卷子目录可以限定视图，持有整卷凭据的客户端仍有后端权限。DB 编号只选择卷所在的数据库，所有 DB 一起备份和故障切换。
- 对象桶开启版本保护，另建备份桶。不要让普通挂载有归档删除权限。留出 Redis fork 写时复制、复制缓冲、AOF 重写和快照空间。`memory_bytes` 示例为 4 GiB，必须低于可用内存并实测峰值。备份工作盘需同时容纳明文 RDB、密文和一份密文回读副本。
- 先定义业务能接受的最长数据回退时间和停机时间。已确认的 Redis 变更、可用的历史归档和已完整上传的文件是三个不同的核验对象。不要根据半小时定时器承诺所有文件最多丢半小时，也不要把切换时间配置当成停机上限。

## 2. 安装程序与分配权限

### 依赖和文件

使用支持 systemd 的 Linux、Python 3.11 以上和同一受维护版本的 Redis 7.2 以上程序。需要 `redis-server`、`redis-sentinel`、`redis-cli` 和 `redis-check-rdb`。备份机另需 GnuPG，使用 S3 时需要带 `--aws-sigv4` 的 curl。按所在发行版安装，避免另一个发行版默认 Redis 实例占用端口。确保服务账户的 PATH 能找到这些程序。

```bash
python3 --version
redis-server --version
command -v redis-sentinel redis-cli redis-check-rdb
gpg --version | head -n 1
curl --help all | grep -- --aws-sigv4
```

从同一版本的仓库根目录安装脚本。以下安装命令使用管理员身份，长期运行的进程使用下表中的普通账户。安装前先核对目标主机和路径。已有配置和持久目录必须保留。

```bash
install -d -m 0755 /opt/brewfs/redis
install -m 0644 deploy/redis/{node,gateway,gateway_quorum,archive,ha_common}.py /opt/brewfs/redis/
```

| 主机账户 | 可读配置和密钥 | 专属可写目录，属主为该账户，权限 0700 |
| --- | --- | --- |
| 节点机 `brewfs-node` | 卷配置、`redis_file`、`sentinel_file` | `/var/lib/brewfs/data-1001`、`/var/lib/brewfs/sentinel-1001` |
| 网关机 `brewfs-gateway` | 卷配置、`redis_file`、`sentinel_file`、`client_file` | `/var/lib/brewfs/redis/personal-1001` |
| 备份机 `brewfs-backup` | 卷配置、`redis_file`、`sentinel_file`、`encryption_file`、`signing_file` 和归档存储凭据 | `/var/lib/brewfs/archive/personal-1001` 和单独的恢复工作目录 |

按角色预建系统账户和同名组，禁止交互登录。例中每台机器只部署一种角色。下面以一台新节点机为例，先确认持久盘已正确挂载。其他机器按表替换账户和目录，备份机的 `brewfs-backup` 账户和组须与仓库单元一致。

```bash
id brewfs-node
install -d -o root -g brewfs-node -m 0750 /etc/brewfs/redis /etc/brewfs/redis/keys
install -d -o brewfs-node -g brewfs-node -m 0700 /var/lib/brewfs/data-1001 /var/lib/brewfs/sentinel-1001
```

配置文件和密钥由管理员管理，可用 `root:角色组`、模式 0640，确保父目录允许该组遍历。共机部署需单独配置访问控制，只下发各角色所需的文件。不要让备份账户写网关目录。节点首次生成的 `redis.conf` 含认证信息，运行中会被改写，同样要保护。见证状态必须跨重启保留，不要放在临时目录、Redis 数据卷的回滚快照或会被清空的缓存盘。

以下是新网关机的准备示例，假设管理员已检查专用持久盘，并在受保护的 `/root/brewfs-staging` 下备好替换了样例地址的 JSON 和单行密钥。其他角色请按表替换用户、目录和密钥清单。首次安装前先确认该账户和目标目录没有被其他服务使用。

```bash
(
set -euo pipefail
role=brewfs-gateway
src=/root/brewfs-staging
dst=/etc/brewfs/redis
state=/var/lib/brewfs/redis/personal-1001
test ! -e "$state"
test ! -e "$dst/personal-1001.json"
getent group "$role" >/dev/null || groupadd --system "$role"
id "$role" >/dev/null 2>&1 || useradd --system --gid "$role" --no-create-home --shell /usr/sbin/nologin "$role"
install -d -o "$role" -g "$role" -m 0700 "$state"
install -d -o root -g "$role" -m 0750 "$dst" "$dst/keys"
install -o root -g "$role" -m 0640 "$src/personal-1001.json" "$dst/"
for key in redis sentinel client; do
  test ! -e "$dst/keys/$key"
  install -o root -g "$role" -m 0640 "$src/keys/$key" "$dst/keys/"
done
)
```

节点机只分发 `redis sentinel` 两份密钥。按示例配置使用 S3 的备份机分发 `redis sentinel archives signing s3`，用 `brewfs-backup` 创建 `/var/lib/brewfs/archive/personal-1001`。只将 `client` 对应的入口口令提供给受管挂载端。共享主机或多卷部署应按卷分开密钥路径和访问权限，不能把示例的同名文件直接覆盖。

### 每卷配置和密钥

将样例另存为 `/etc/brewfs/redis/personal-1001.json`，在每个角色主机上部署相同的拓扑和卷标识。密钥路径是主机上的绝对路径。配置里的路径可以相同，实际密钥按角色分发。

| 字段 | 检查项 |
| --- | --- |
| `volume`、`database` | 卷名也是 Sentinel 监控名，用 1 至 64 个英文字母、数字、短横线或下划线。DB 为 0 至 15，示例为 0。文件名与 systemd 实例名保持一致 |
| `nodes`、`sentinels` | 两组各三个不同的固定 IPv4 地址和端口。首次启动索引 0 为主，故障切换后保持原数组顺序 |
| `listen`、`client_file` | 示例在入口主机回环地址监听。建议始终配置独立的客户端口令，非回环监听时程序强制要求该文件 |
| `state`、`archive_state` | 前者存放网关确认记录，后者存放归档临时文件、锁和成功标记。分开指定并使用独立容量配额 |
| `redis_file`、`sentinel_file` | 分别供数据节点和哨兵认证。每个文件一行，两个值须不同，各 32 至 128 个英文字母、数字、短横线或下划线。同一集群各机使用相同的对应值 |
| `encryption_file`、`signing_file` | 相互独立的加密口令和 HMAC 密钥，每个至少 32 字节。可为每项单独生成 32 个随机字节的十六进制文本。离线保存历史密钥和适用时间范围 |
| `s3` | `url` 指向独立归档桶或专用前缀，使用 HTTPS。指定 `region`，`credentials_file` 内写一行 `access-key:secret-key`。验证目标支持条件 PUT、读回和单对象大小上限 |
| `archive_dir` | 使用独立备份盘时移除整个 `s3` 字段，改填绝对目录。任务启动前确认实际挂载，防止磁盘离线后写入系统盘 |

不要把真实密钥放入仓库、命令行或日志。换密钥前先验证旧备份可还原。更改 JSON 不会重写运行中节点的密码、端口或持久化策略。执行以下检查可验证 JSON、卷名、DB 范围和两组端点数量，还须分别验证目录、连通性、密钥和端口。

```bash
cd /opt/brewfs/redis
cfg=/etc/brewfs/redis/personal-1001.json
python3 -c 'from ha_common import config; import sys; c=config(sys.argv[1]); print(c["volume"], c.get("database", 0))' "$cfg"
```

<a id="start"></a>
## 3. 从空卷启动 Redis 和 Sentinel

**本节只初始化新的空目录。** 已有 Redis 实例按[迁移分支](#enroll)处理。`node.py` 会在指定目录创建 `redis.conf` 并以前台进程运行。再次启动必须保留该文件及其所在目录。配置丢失时程序会拒绝自动初始化。

### 托管节点进程

下面是本手册提供的 systemd 模板示例。可由已有进程管理器执行相同命令。节点和网关模板需自行创建，仓库直接提供了归档的 service 和 timer。节点机将下列内容保存为 `/etc/systemd/system/brewfs-redis@.service`。

```ini
[Unit]
Description=BrewFS Redis node or Sentinel %i
Wants=network-online.target
After=network-online.target
RequiresMountsFor=/var/lib/brewfs
StartLimitIntervalSec=300
StartLimitBurst=3

[Service]
Type=simple
User=brewfs-node
Group=brewfs-node
UMask=0077
EnvironmentFile=/etc/brewfs/redis/%i.env
ExecStart=/usr/bin/python3 /opt/brewfs/redis/node.py ${CFG} ${KIND} ${INDEX} ${ROOT} $FIRST_START
Restart=on-failure
RestartSec=10s
TimeoutStopSec=5min

[Install]
WantedBy=multi-user.target
```

在 A、B、C 分别准备以下两个环境文件。每台机器用自己的 `INDEX`，A 为 0、B 为 1、C 为 2。`ROOT` 须指向本机对应角色的独立持久目录。若实际数据盘挂在更深层的路径，请同步调整 `RequiresMountsFor`。环境文件由 root 管理。

`/etc/brewfs/redis/personal-1001-data.env` 在 A 上的内容如下。

```ini
CFG=/etc/brewfs/redis/personal-1001.json
KIND=nodes
INDEX=0
ROOT=/var/lib/brewfs/data-1001
FIRST_START=--bootstrap
```

`/etc/brewfs/redis/personal-1001-sentinel.env` 在 A 上的内容如下。

```ini
CFG=/etc/brewfs/redis/personal-1001.json
KIND=sentinels
INDEX=0
ROOT=/var/lib/brewfs/sentinel-1001
FIRST_START=--bootstrap
```

1. 三台机器先运行 `systemctl daemon-reload`。启动 A 的数据服务，再启动 B、C 的数据服务。等两个副本都跟上主库后，在三台机器启动 Sentinel 服务。
2. **每个实例首次生成配置后，立即把对应环境文件末行改为 `FIRST_START=`**，保留等号。以后 systemd 会从同一目录读取持久配置。切主后不要把索引 0 强行设回主库。只修改环境文件不需要重启正在运行的进程。
3. 确认上述变更后再设置开机自启。若首次启动失败，先检查日志和目录状态。已生成配置时应去掉初始化参数，不要清空目录重来。

```bash
# 每台数据节点按上述顺序执行第一行。复制就绪后再执行第二行。
systemctl start brewfs-redis@personal-1001-data.service
systemctl start brewfs-redis@personal-1001-sentinel.service
# 两份 FIRST_START 均已置空后执行
systemctl enable brewfs-redis@personal-1001-{data,sentinel}.service
systemctl status brewfs-redis@personal-1001-{data,sentinel}.service --no-pager
```

### 核对实际生效的持久化参数

从获授权的运维主机执行以下只读检查，替换地址并逐台重复。`--askpass` 交互输入口令。6379 使用 Redis 口令，26379 使用 Sentinel 口令。网关不提供管理命令，不能在端口 6380 上执行这些检查。

```bash
host=10.55.0.11
redis-cli -h "$host" -p 6379 --askpass CONFIG GET appendonly appendfsync no-appendfsync-on-rewrite aof-load-truncated maxmemory maxmemory-policy min-replicas-to-write min-replicas-max-lag save stop-writes-on-bgsave-error
redis-cli -h "$host" -p 6379 --askpass INFO persistence
redis-cli -h "$host" -p 6379 --askpass INFO replication
redis-cli -h "$host" -p 26379 --askpass SENTINEL CKQUORUM personal-1001
redis-cli -h "$host" -p 26379 --askpass SENTINEL MASTER personal-1001
redis-cli -h "$host" -p 26379 --askpass SENTINEL REPLICAS personal-1001
```

| 检查项 | 放行条件 |
| --- | --- |
| AOF | `appendonly yes`、`appendfsync always`、`no-appendfsync-on-rewrite no`、`aof-load-truncated no`。`loading=0`、`aof_enabled=1`、`aof_last_write_status=ok`，确认无重写错误 |
| RDB | `save 900 1` 表示满足时间和变更条件后触发，`stop-writes-on-bgsave-error yes`。核对 `rdb_last_bgsave_status` 和磁盘余量。本地快照不能代替异机归档 |
| 容量和复制 | `maxmemory-policy noeviction`、`min-replicas-to-write 1`、`min-replicas-max-lag 5`，副本只读。正常状态一主两副本，副本 `master_link_status=up` 且未在全量同步。内存耗尽仍会拒绝写入 |
| Sentinel | 三台均发现对方和两个副本，`CKQUORUM` 成功，主库地址和 `config-epoch` 一致。正常应完成三方检查，故障状态下网关至少要求两方通过并同意同一主库和代次 |

Redis 在没有合格副本时会拒绝写入。若磁盘故障、AOF 截断或快照失败，保留故障介质副本，先确认是否能从健康副本恢复。不要通过降低落盘级别、允许淘汰、跳过 AOF 校验或关闭写保护恢复业务。

<a id="enroll"></a>
## 4. 接入唯一写入口

### 选择且只执行一种登记方式

在网关机设置以下变量。确认 `state` 是正确的持久目录，且没有第二个网关进程或直连写者。

```bash
cfg=/etc/brewfs/redis/personal-1001.json
gateway=/opt/brewfs/redis/gateway.py
```

**A. 全新空卷。** 选定的 DB 必须为空。下列命令仅执行一次，初始化完成后退出。随后启动常驻服务。

```bash
sudo -u brewfs-gateway /usr/bin/python3 "$gateway" "$cfg" --init
```

**B. 迁移已有的普通 Redis 卷。** 仅适用于没有 HA 标记、已有根 inode 且完全静止的卷。先备份元数据及配套对象版本并验证恢复。暂停新写入，确认上传排空，停止所有挂载、后台 GC 和旧写入口，保留本地失败副本。限制直连访问。对已有数据按照 [Redis 官方持久化步骤](https://redis.io/docs/latest/operate/oss_and_stack/management/persistence/) 安全启用 AOF，等待初次重写成功并持久化设置。不要把只有 RDB 的实例直接改成 AOF 模式后重启。已有数据目录禁止使用 `node.py --bootstrap`。

按第 3 节核对全部持久化和复制条件。以下示例假设已从 Sentinel 确认当前主库是 A。检查目标 DB 的根、会话和标记，预期分别为 1、0、0。`run_id` 取自当前主库进程，进程重启或切主后必须重新核实。网关机执行登记时传入这个值。

```bash
primary=10.55.0.11
db=0
redis-cli -h "$primary" -p 6379 --askpass -n "$db" EXISTS i1
redis-cli -h "$primary" -p 6379 --askpass -n "$db" ZCARD allsessions
redis-cli -h "$primary" -p 6379 --askpass -n "$db" EXISTS __brewfs:ha:commit
redis-cli -h "$primary" -p 6379 --askpass INFO server | grep '^run_id:'
read -r -p '核对后输入当前主库的 run_id 值 ' run_id
sudo -u brewfs-gateway /usr/bin/python3 "$gateway" "$cfg" --adopt "$run_id"
```

**C. 已经启用 HA 的卷或登记时发生中断。** 保留原来的 `witness.json`。已有见证时不执行 `--init` 或 `--adopt`。若中断发生在首次登记，先核实卷、DB、原主库身份、写者隔离和见证状态，再以普通模式启动进行校验。若见证丢失或标记不符，保持停写，转入[隔离恢复](#restore)。不要自行生成确认记录或删掉 Redis 标记。

### 常驻网关与客户端

在网关机创建 `/etc/systemd/system/brewfs-gateway@.service`，将挂载依赖与实际 `state` 路径对齐。

```ini
[Unit]
Description=BrewFS metadata gateway %i
Wants=network-online.target
After=network-online.target
RequiresMountsFor=/var/lib/brewfs/redis/%i
StartLimitIntervalSec=300
StartLimitBurst=3

[Service]
Type=simple
User=brewfs-gateway
Group=brewfs-gateway
UMask=0077
ExecStart=/usr/bin/python3 /opt/brewfs/redis/gateway.py /etc/brewfs/redis/%i.json
Restart=on-failure
RestartSec=10s

[Install]
WantedBy=multi-user.target
```

```bash
systemctl daemon-reload
systemctl enable --now brewfs-gateway@personal-1001.service
journalctl -u brewfs-gateway@personal-1001.service -n 30 --no-pager
redis-cli -2 -h 127.0.0.1 -p 6380 -n 0 --askpass PING
```

看到日志 `volume personal-1001 ready at Sentinel epoch …`，用 `client_file` 对应的口令得到 `PONG` 后，先接一台受管测试客户端。非零 DB 必须显式选择同一个编号。示例隧道将 Windows 的 `127.0.0.1:16379` 转到网关机的 `127.0.0.1:6380`，对应 [Windows 配置](windows-client.md#config) 的 `meta.redis.url`。用户只持有当前卷的入口和数据桶凭据。确认对象桶、读取、写入、显式刷新、重新挂载和第二台机器的写锁后再放行。

<a id="failover"></a>
## 5. 理解切换和文件锁

网关对读写串行排序。正常运行时选主和健康检查结果最多缓存半秒，变更前仍会核对提交标记。每次变更先将待确认标记写入独立见证盘，再在同一 Redis 事务写入业务变更和标记。随后在原连接执行 `WAITAOF 1 1 2500`，要求主库和至少一个副本落盘并持久化见证。额外的同步写和网络往返会增加小文件延迟，按实际并发和 P99 验收。入口只实现 BrewFS 所需的 RESP2 子集，单帧上限 64 MiB。

| 状态 | 自动行为 | 运维动作 |
| --- | --- | --- |
| 主库失联 | 默认 `down_ms=5000`，Sentinel 法定票数 2，`failover-timeout` 为 60000 毫秒，逐台同步副本 | 看三台哨兵的主库、代次和日志。检测、选举、同步与客户端重试都会影响时长 |
| 新主就绪 | 网关确认多数意见、角色、持久化、在线副本和代次，要求 Redis 标记匹配已确认值或唯一待确认值，再次落盘并核对选举后恢复转发 | 验证入口 PING、原有文件哈希、跨端写锁和新写入。旧主重入后确认其为副本且已追上 |
| 无多数、标记分叉、无合格副本或落盘失败 | 暂停转发或返回 `BrewFS unavailable or outcome unknown`。已发送且结果未知的变更不会自动重放 | 保留客户端源文件、缓存和错误。重开核对目标版本后再处理，不能盲重试追加、删除或改名 |
| 网关进程或主机丢失 | 单机模式由 systemd 用原见证重启。[双候选模式](redis-gateway-ha.md#ha)通过 etcd 和 Redis 网关标记自动切换 | 单机跨主机迁移须先隔离旧网关并验证见证。双候选模式检查 etcd 多数和唯一持有者，不得启动旧单机程序 |
| 持锁客户端崩溃 | 严格模式下持锁会话不会仅因长时间心跳缺失被回收 | 先确认旧进程已不能访问元数据和对象桶，保存本地写回数据，核查选举、提交记录和会话，再处理遗留锁。不要批量清会话或将查询超时当作释放 |

主库切换保护的是经这个入口确认的 Redis 操作。旧客户端直连、两份独立网关、对象桶损坏、多个持久盘同时丢失都超出这个保护范围。出现网关见证写盘错误时，先恢复磁盘可用性和唯一性，再用原状态重启。系统不会为操作员自动合并两个写入历史。

<a id="archive"></a>
## 6. 定时加密归档

### 先跑通一次真实备份

归档从已经追上主库的副本获取全实例快照。任务核对当前选主、复制 ID 和偏移，要求副本不在全量同步或生成快照，然后用 `redis-cli --rdb` 导出并复核代次和复制历史。通过 `redis-check-rdb` 后，GnuPG 加密 RDB。每次产生一个唯一的 `BACKUP_ID`，向目标写入两个文件。

| 文件 | 内容 |
| --- | --- |
| `<BACKUP_ID>.gpg` | AES-256 对称加密的 RDB，包含整个 Redis 实例 |
| `<BACKUP_ID>.json` | 卷、DB、ID、UTC 开始时间、选举代次、复制 ID 与前后偏移、明文和密文 SHA-256，以及用独立密钥生成的 HMAC |

两个文件各自上传并读回核对哈希后，才原子更新 `archive_state/last-archive.json` 并输出 ID。前后偏移仅表示快照采集窗口。清单的 `scope` 为 `metadata-only`，不包括对象桶、客户端缓存或网关见证文件。

在备份机从仓库根目录安装[归档服务](../../deploy/redis/brewfs-archive@.service)和[定时器](../../deploy/redis/brewfs-archive@.timer)。先确认备份账户能读到所需文件，归档工作盘有空间，备份桶和备份账户的 PUT、GET 权限已就绪。

```bash
install -m 0644 deploy/redis/brewfs-archive@.service deploy/redis/brewfs-archive@.timer /etc/systemd/system/
systemctl daemon-reload
unit=brewfs-archive@personal-1001
systemctl start "$unit.service"
systemctl show "$unit.service" -p Result -p ExecMainStatus
journalctl -u "$unit.service" -n 40 --no-pager
```

首次运行应得到 `Result=success` 和 `ExecMainStatus=0`。oneshot 成功后通常回到 inactive。用备份账户检查实际成功标记，核对输出 ID 与日志中的 ID 一致，并在目标上确认同名密文和清单都存在。

```bash
marker=/var/lib/brewfs/archive/personal-1001/last-archive.json
sudo -u brewfs-backup python3 - "$marker" <<'PY'
import datetime as dt
import json
import pathlib
import sys
p = pathlib.Path(sys.argv[1])
m = json.loads(p.read_bytes())
if (m["volume"], m["database"], m["scope"]) != ("personal-1001", 0, "metadata-only"):
    raise SystemExit("unexpected volume, DB or scope")
age = dt.datetime.now(dt.timezone.utc) - dt.datetime.fromisoformat(m["started"])
print(m["id"], m["started"], "age_minutes", int(age.total_seconds() / 60))
PY
```

- 标记和 `archive.lock` 都在 `archive_state`。仅当未设置该字段时两者回退到 `state`。拆分账户后同步更新监控路径，旧标记不会继续更新。不要给备份账户放开见证目录权限。
- 标记只用于定位和监控。恢复时要验证远端清单签名和内容。若上传成功但进程报错，检查服务退出码、标记和真实目标。不要单凭发现两个对象就认定任务成功。上次成功的标记可能仍在。
- 安排第一次[离线恢复](#restore)，成功后再启用定时器。使用挂载盘作归档目标时，为服务添加对应的 `RequiresMountsFor` 依赖和实际挂载检查。

### 启用与监控

```bash
systemctl enable --now brewfs-archive@personal-1001.timer
systemctl list-timers --all brewfs-archive@personal-1001.timer
journalctl -u brewfs-archive@personal-1001.service --since '2 hours ago' --no-pager
```

- 仓库定时器按 **UTC 每小时 00 和 30 分**触发，随机错峰最多 60 秒，调度精度 5 秒。`Persistent=true` 在错过调度后补执行一次，不补齐每个历史时点。调度不依赖 Windows 在线。
- 单次启动超时 25 分钟。失败后隔 2 分钟重试，15 分钟内最多启动 3 次。超过限制时先解决原因，查明状态后才用 `systemctl reset-failed brewfs-archive@personal-1001.service` 并手动验证。持续超时要测算实际 RDB 大小、导出、加密和双向传输耗时，调整任务窗口。
- 同卷的备份与恢复共用非阻塞文件锁，只在同一目录生效。每卷只指定一台调度机。不要靠删除锁文件解决并发。长时间恢复演练使用独立恢复环境及独立工作目录，避免干扰日常调度。
- 建议监控两项年龄，最近成功元数据清单的 `started`，以及最近同时核实了对象版本的完整恢复点。标记缺失、卷号不符、任务失败立即排查。建议 45 分钟预警，60 分钟告警并暂停有破坏性的清理。这是运维目标，需要另行配置告警。
- 默认不会自动淘汰归档。管理员应按容量和合规要求统一管理密文、清单、对应版本和历史密钥。普通文件的[回收站策略](trash-gc.md)独立生效，默认永久保留。不要用删除数据桶历史对象的方式处理容量告警。

<a id="restore"></a>
## 7. 从归档恢复

### 7.1 选择恢复点和隔离环境

1. 记录事件时间、卷名、DB、配置版本、最后确认的提交、对象桶和客户端上传状态。事故恢复时冻结故障卷的写入和 GC，保留原介质、见证、日志及本地未提交副本。日常恢复演练无需停生产卷，使用隔离副本。
2. 从归档目录或桶选出事故发生前的 ID，确认对应的 `.json` 与 `.gpg` 都存在。不能只选最新标记。准备当时使用的加密和签名密钥、归档只读凭据。记录匹配的数据对象版本清单或一致快照。
3. 在恢复机安装同版脚本与校验工具。恢复配置沿用归档的 `volume` 和 `database`、归档位置和历史密钥。保留合法的三节点和三哨兵配置结构，将 `archive_state` 指向恢复机独立工作目录。`--restore` 只读取归档并创建新文件，无需连接生产 Redis。恢复机不应持有生产数据桶的写权限。

### 7.2 校验并加载到独立 Redis

用有权读归档和密钥的非特权恢复账户在 Bash 中执行。示例假定使用 DB 0。将 `cfg` 改为恢复机上已核对的配置，按提示输入裸 ID，不带扩展名。目录和输出文件使用新路径。示例在本机临时目录存放明文，实际演练请选择受保护、容量足够的专用磁盘并保持 Unix 套接字路径短小。

```bash
(
set -euo pipefail
umask 077
cfg=/etc/brewfs/redis/personal-1001.json
db=0
read -r -p '输入已核对的 BACKUP_ID ' backup_id
work=$(mktemp -d /tmp/brewfs-restore.XXXXXXXX)
printf '恢复目录 %s\n' "$work"
python3 /opt/brewfs/redis/archive.py "$cfg" --restore "$backup_id" --output "$work/dump.rdb"
redis-check-rdb "$work/dump.rdb"
sha256sum "$work/dump.rdb"

sock="$work/check.sock"
redis-server --port 0 --unixsocket "$sock" --unixsocketperm 700 \
  --dir "$work" --dbfilename dump.rdb --appendonly no --save '' \
  --daemonize no >"$work/redis.log" 2>&1 &
pid=$!
trap 'if kill -0 "$pid" 2>/dev/null; then kill -TERM "$pid"; wait "$pid"; fi' EXIT
for attempt in {1..300}; do
  if [ -S "$sock" ] && [ "$(redis-cli -s "$sock" PING)" = PONG ]; then break; fi
  kill -0 "$pid"
  sleep 1
done
test "$(redis-cli -s "$sock" PING)" = PONG
redis-cli -s "$sock" -n "$db" DBSIZE
redis-cli -s "$sock" -n "$db" EXISTS i1
redis-cli -s "$sock" -n "$db" EXISTS __brewfs:ha:commit
redis-cli -s "$sock" INFO keyspace
)
```

恢复工具依次验证 HMAC、卷名、ID、DB、密文哈希、解密后的 RDB 哈希和 RDB 格式。任一步失败就停止，保留证据并换用核实过的恢复点。不会覆盖已有文件。示例只开私有 Unix 套接字，退出时关闭自己启动的进程，保留恢复目录以便核验。恢复文件含明文，验收完按敏感数据规程处理。

已使用的普通卷通常应有根 inode `i1`，严格模式快照还应有提交标记。确认目标 DB、键数量和业务抽样符合预期。空白新卷可能尚无根 inode。键数量会受过期键影响，不能单独作为恢复成功证据。示例的 `--appendonly no` 只用于读取隔离的 RDB，禁止将它套用到在线节点。

### 7.3 恢复完整文件并决定是否切回

**导出 RDB 成功只完成了元数据恢复。** 当前工具没有从历史 RDB 自动重建匹配见证、复制文件桶或一键切换生产卷的命令。恢复的 Redis 可能带有旧的提交标记、会话和未决操作。`--init` 要求空库，`--adopt` 只接管无标记普通卷，两者都不能拿来重置已有 HA 历史。

| 阶段 | 操作与通过条件 |
| --- | --- |
| 备齐对象 | 还原到独立新桶，按所选时点复制对应版本，包括已提交切片、合并对象、回收站保留对象和旧版本布局。核对版本、大小及校验值。若对象缺失或复制滞后，只记录元数据恢复成功 |
| 核对业务 | 在隔离环境中用配套的元数据副本和新桶验证目录、文件长度和 SHA-256、ACL、命名流、回收站和关键应用。保留只读基线；需要挂载或写入测试时使用额外的可丢弃副本，避免后台任务改动基线 |
| 选择上线方式 | 若原复制组和最新见证完整，优先修复原组并走正常重启与校验。若只能退回历史点，优先建立全新空 HA 卷和新桶，通过文件系统迁入已验证的文件，单独核对 ACL、属性、链接、命名流和回收站处理清单。文件级复制不会自动保留原 inode、会话或历史回收站 |
| 切换 | 确认旧入口和旧写者都已隔离，对照分配计数器、上传进度和对象清单。先放行少量受管客户端，验证重挂、读取、写入、锁交接和再备份。明确未恢复范围并获得业务确认后再开放其余写者，最后恢复 GC |
| 回退 | 保留旧环境和验收记录。新卷已经接收写入后，先停写并核对两侧增量，不能直接把入口指回旧卷。记录恢复点的数据时间、实际耗时和未恢复文件 |

若当前没有历史对象版本清单，应在停写、排空上传、冻结 GC 后制作彼此匹配的元数据与对象副本，并在独立环境验证。事后为对象桶开启版本保护无法找回已经物理清理的数据。未完成上传的内容按[客户端离线恢复](windows-client.md#uploads)单独处理。

## 8. 上线验收与值班检查

### 常见启动和备份错误

| 现象或日志 | 排查顺序 |
| --- | --- |
| `bootstrap requires a new empty directory` | 核对主机索引、持久盘挂载和 `redis.conf`。已初始化的实例清空 `FIRST_START` 变量后再重启，保留数据目录 |
| `missing persisted config` | 先确认目标盘和目录正确，再找回该节点的持久配置。禁止对原目录自动重新引导 |
| `no Sentinel majority` 或 `not ready` | 查看三台 `CKQUORUM`、主库地址、代次、角色、复制及持久化检查。核对哨兵和数据节点各自的认证文件 |
| `no caught-up replica` 或 `replication generation changed during snapshot` | 检查同步进度、复制 ID、偏移和后台快照状态，等切换完成或副本追平后重试，不跳过校验 |
| `Permission denied` 或成功标记过旧 | 用备份账户检查工作盘、路径、容量、密钥可读性和目标权限。检查是否仍监控旧 `state`。确认 timer 的上次触发与 service 的退出结果 |
| `manifest verification failed` 或 `checksum mismatch` | 核实原卷、DB、ID、历史密钥及对象版本，保留该恢复点，改用另一份受信任的副本。禁止手改清单绕过校验 |

### 验收项目

在装有相关工具的隔离测试机，从仓库根目录运行真实进程测试。测试使用临时目录和回环地址，不需要传入生产地址。

```bash
python3 deploy/redis/test_ha.py -v
```

[测试套件](../../deploy/redis/test_ha.py) 使用三个 Redis、三个 Sentinel 和一个网关，覆盖主库退出、旧主重入、持久化重启、写确认中断、拒绝异常路由、非零 DB 迁移和归档恢复。还要在部署环境逐项验收以下内容。

- **重启与切换**　在专用演练卷写入已知文件并显式刷新，记录哈希和主库代次。先重启一个副本，等追平，再模拟主库退出。记录停止服务和恢复服务时间，核对新主、在线副本、标记、哈希与旧主重新加入。不得以手工改写见证的方式使测试通过。
- **文件锁**　按[双端测试说明](../../deploy/redis/README.md#本地演练)运行 [test-winfsp.ps1](../../deploy/redis/test-winfsp.ps1)。由演练环境提供只操作测试组的停止和确认脚本块。A 持有写句柄时 B 的写打开必须被拒绝，切换后 A 继续写成功，A 关闭并提交后 B 才能接手。核对最终文件哈希。
- **归档恢复**　用真实备份账户运行一次 service，确认退出码、归档 ID、远端两个文件与本地成功标记。独立加载恢复文件，验证旧时点内容。测试不应修改网关见证目录。另做对象桶配套恢复，记录可恢复的最晚业务时间。
- **日常巡检**　监控磁盘与内存余量、AOF 和 RDB 最近结果、复制延迟、选举代次、在线副本数、网关暂停日志、未知结果、长期写锁、归档年龄和最近一次完整恢复演练。按卷保存报告，禁止记录密码或原始密钥。

更多取舍见[个人卷与灾难恢复设计](redis-recovery.md)。单机回环测试能验证流程，多机断电、真实跨区延迟和大容量恢复用时仍需在部署环境实测。
