# 主备网关自动接管与每日备份

在[服务端部署手册](redis-deployment.md)的三台 Redis 和三台 Sentinel 基础上，按卷选择下列功能。两项都需要显式部署，已有单网关与半小时归档继续工作。

| 需求 | 部署选择 |
| --- | --- |
| 网关主机故障后自动切换 | 两个网关候选进程、独立的三节点 etcd、靠近挂载端的会话转发器 |
| 每晚保留独立的恢复点 | AOF 持续落盘，夜间从同步副本导出加密 RDB，单独设置备份桶或存储目录 |
| 整个卷恢复到某个时点 | 同时保留、核验相应版本的数据桶，演练离线恢复和业务验收 |

<a id="ha"></a>
## 1. 自动切换的边界

```text
挂载 ── 稳定的本地入口 --relay ─┬─ 网关 A ─┬─ 共用一个 etcd 集群，保存所有权与持久见证
                              └─ 网关 B ─┘
                              只有当前持有者转发到 Sentinel 确认的 Redis 主库
```

- 两个候选使用同一个卷名、DB、数据节点、哨兵、口令和 etcd 集群。etcd 在 Redis 复制组之外，三成员独立持久化、跨故障域运行。每个卷只有一个有效持有者。Redis 主库仍由 Sentinel 选举。
- etcd 的 `/brewfs/gateway/<volume>/owner` 随租约过期。`/brewfs/gateway/<volume>/witness` 持久保存已确认值、最多一个待确认值和选举代次。正常写入前、返回成功前都以事务比较网关身份和见证版本。读取结果也要确认所有权。
- 候选接管时先核对 Redis 角色、复制、持久化、选主代次和已知提交，再在 Redis 事务中写入新网关标记 `__brewfs:ha:gateway`，完成 `WAITAOF 1 1 2500` 并确认见证后才提供服务。变更先 WATCH 网关标记和提交标记，再记录待确认值。旧进程在 WATCH 后暂停，恢复时它的旧事务会因新标记而中止。
- 持有者退出或失去租约后，备用进程自动竞选。不可确认 etcd 多数、Redis 代次、提交记录或副本落盘时，入口停止提供成功确认。此时应保留客户端草稿并检查状态。不得通过删除锁、见证或手工指定旧主恢复写入。
- 保护范围是**经同一受控入口、得到成功确认的 Redis 变更**。断线时已经发出、没有收到明确结果的写入仍可能已执行，客户端可能看到 I/O 错误。读取和发送前的连接检查可以重试，结果未知的写和 EXEC 不自动重发。重新核对文件和应用状态后再决定下一步。
- Redis 的写锁与客户端会话跟随卷。切换不删除会话、不会替其他用户解锁。挂载进程崩溃时，仍要先隔离旧写者、保存其未提交副本，按[遗留锁处理](redis-deployment.md#failover)核验。
- 方案不能处理绕过网关的旧写者、复制出两套独立控制面、错误回滚见证、全部已确认副本丢失或对象存储损坏。切换有等待时间，增加 etcd 往返和落盘成本。上线前测量小文件吞吐、P99 和真实网络分区下的恢复时间。

## 2. 配置两个候选

先按[节点与网关部署](redis-deployment.md#start)完成数据节点和 Sentinel 的准备。两台候选都安装同一版本的 `gateway.py`、`gateway_quorum.py`、`ha_common.py`。服务沿用 [brewfs-gateway@ 模板](redis-deployment.md#enroll)。每台机器为自己的 `state` 目录保留独立的本机进程锁，集群模式使用 etcd 中的见证。不要把一台机器上的本机锁目录同步给另一台。

准备支持 v3 JSON API 的 etcd 集群。验证三个成员的集群 ID 一致、磁盘与配额健康、服务时钟同步，启用双向 TLS，网关证书只允许访问本卷的键前缀以及所需的租约操作。部署前验证 `/v3/lease/grant`、`/v3/kv/range`、`/v3/kv/txn` 可用。三台成员必须属于同一集群，严禁以备份克隆另一个活动 etcd。私钥只允许网关账户读取。测试仅对 `127.0.0.1` 放行明文 etcd。

两边分别以 [volume.example.json](../../deploy/redis/volume.example.json) 为基础，加入以下顶层字段。`lease_seconds` 允许 5 至 60 的整数，默认 12。持有者每隔约三分之一租期在校验身份后续租。实际接管还需要等待选主、重新认证和落盘，租期并非停机时限。

```json
{
  "gateway_ha": {
    "endpoints": [
      "https://10.55.2.11:2379",
      "https://10.55.2.12:2379",
      "https://10.55.2.13:2379"
    ],
    "lease_seconds": 12,
    "ca_file": "/etc/brewfs/redis/keys/etcd-ca.pem",
    "cert_file": "/etc/brewfs/redis/keys/gateway.pem",
    "key_file": "/etc/brewfs/redis/keys/gateway-key.pem"
  }
}
```

网关 A、B 的 `listen` 分别改为 `10.55.1.11:6380` 和 `10.55.1.12:6380`。这两个地址使用受控加密网络，外部监听必须配置 `client_file`。只允许受管转发器访问候选端口。两个候选都不能通过外部负载均衡轮询直连 Redis。

### 离线登记，只在一台候选机上执行一次

| 现状 | 操作 |
| --- | --- |
| 新建未使用的空卷 | 在已配置 `gateway_ha` 的一台候选上执行 `--init` |
| 从未登记的普通卷迁入 | 按[离线接管流程](redis-deployment.md#enroll)确认根 inode、旧客户端退出和主库进程身份后，使用 `--adopt RUN_ID` |
| 从旧版单网关迁入 | 先排空上传和后台任务，卸载所有客户端，停止并隔离旧网关，保留原 `witness.json`。必须无活动会话、无未确认提交、etcd 无此卷见证。原网关主机改用新配置和程序后按下例导入 |
| etcd 已有见证 | 常规启动，无登记参数。遇到异常先检查见证、Redis 标记与选主状态，禁止重复初始化 |

```bash
# 仅用于从单网关迁移，使用保留原见证的那台主机
sudo -u brewfs-gateway /usr/bin/python3 /opt/brewfs/redis/gateway.py \
  /etc/brewfs/redis/personal-1001.json --import-witness
```

导入成功后旧文件不再更新，不能用它回滚或启动旧网关。若登记中断，先核实 etcd 是否已有见证和 Redis 端实际标记，再处理。etcd 或见证丢失时保持停写，按[灾难恢复](redis-deployment.md#restore)核验配套副本。不能用旧的 etcd 快照强行接管较新的 Redis。

两台机器都启动常驻服务。一个持有者监听，另一个进程等待。首次退出、重新竞选和故障重启由 systemd 的 `Restart=on-failure` 配合。监控启动次数限制。不要用直接连接两端的端口是否同时存在来判断主权，暂停的旧进程可能暂时保留套接字。

```bash
systemctl daemon-reload
systemctl enable --now brewfs-gateway@personal-1001.service
journalctl -u brewfs-gateway@personal-1001.service -n 40 --no-pager
```

## 3. 让客户端保留会话

每个受管接入点运行独立的 `gateway.py --relay`。转发器在本地处理客户端认证、DB 选择和事务排队，连接已取得所有权并确认卷名的网关。已断开的旧连接在发送新写入前重建。重新连通时恢复认证和 DB。单纯的 TCP 代理可能在切换时中断旧的客户端连接。

使用独立的 `brewfs-relay` 用户和组。安装与网关同版的三个 Python 文件及[转发服务](../../deploy/redis/brewfs-relay@.service)。下面是 `/etc/brewfs/relay/personal-1001.json` 的完整示例。共用的配置校验要求提供节点与哨兵列表，转发器只连接 `gateway_relay` 地址。不向转发器下发 Redis 管理、哨兵、etcd 或归档密钥。入口口令与候选的 `client_file` 内容相同。

```json
{
  "volume": "personal-1001",
  "database": 0,
  "listen": "127.0.0.1:16379",
  "client_file": "/etc/brewfs/relay/keys/personal-1001",
  "gateway_relay": ["10.55.1.11:6380", "10.55.1.12:6380"],
  "nodes": ["10.55.0.11:6379", "10.55.0.12:6379", "10.55.0.13:6379"],
  "sentinels": ["10.55.0.11:26379", "10.55.0.12:26379", "10.55.0.13:26379"]
}
```

```bash
install -m 0644 deploy/redis/brewfs-relay@.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now brewfs-relay@personal-1001.service
redis-cli -2 -h 127.0.0.1 -p 16379 --askpass -n 0 PING
```

只有收到 `PONG` 并通过业务读写和双端锁验证才放行。Windows 客户端通过本机受控隧道访问该端点，挂载参数见[客户端指南](windows-client.md#config)。避免所有机器共用一台无冗余转发机。转发器自身不保存见证。转发机或客户端本身故障时客户端需要重连。入口断连期间可能出现暂时阻塞或错误，禁止把网络超时解释成对方已经释放文件。

在等待恢复期间，网关和转发器一旦检测到下游连接关闭，会放弃该连接尚未发送的变更。只发生应用超时、连接仍在，或者写入已发出时，操作仍可能完成。先核对状态再决定如何处理，避免重复写入。

<a id="nightly"></a>
## 4. 每天夜间的独立恢复点

持续开启原有 `appendfsync always` 和 `WAITAOF`。每天低峰期额外从健康副本导出一次全实例 RDB，执行格式检查、加密、签名和远端读回校验。任务不复制正在写入的多段 AOF，不依赖 PostgreSQL，不自动清理归档。它提供按日的元数据恢复点，不能按任意秒回放历史。保留半小时任务可缩短回退窗口。

备份机沿用[定时归档配置](redis-deployment.md#archive)。在其卷 JSON 中增加以下顶层字段。夜间桶或前缀应独立配置版本保护和保留策略。`credentials_file` 仍为单行 `access-key:secret-key`。如改用已挂载的专用备份盘，整个 `nightly` 的值改为 `{"archive_dir":"/srv/nightly/personal-1001"}`。确认磁盘实际已挂载并设置依赖。

```json
{
  "nightly": {
    "s3": {
      "url": "https://storage.example.invalid/brewfs-daily/personal-1001",
      "region": "us-east-1",
      "credentials_file": "/etc/brewfs/redis/keys/s3-nightly"
    }
  }
}
```

先运行一次真实服务并从打印的 ID 恢复到隔离目录。安装命令在仓库根目录执行，恢复目录须预建、由备份账户独占。

```bash
install -m 0644 deploy/redis/brewfs-nightly@.{service,timer} /etc/systemd/system/
systemctl daemon-reload
systemctl start brewfs-nightly@personal-1001.service
systemctl show brewfs-nightly@personal-1001.service -p Result -p ExecMainStatus
journalctl -u brewfs-nightly@personal-1001.service -n 40 --no-pager
read -r -p '输入夜间归档 ID ' backup_id
sudo -u brewfs-backup python3 /opt/brewfs/redis/archive.py \
  /etc/brewfs/redis/personal-1001.json --nightly --restore "$backup_id" \
  --output /srv/restore/personal-1001/new.rdb
```

核对 `archive_state/last-nightly.json`、远端清单 ID、RDB 哈希和独立 Redis 加载结果。夜间和半小时恢复分别使用各自的目标与标记。恢复目标必须不存在。按[独立恢复步骤](redis-deployment.md#restore)验证完毕后，再启用定时器。

```bash
systemctl enable --now brewfs-nightly@personal-1001.timer
systemctl list-timers --all brewfs-nightly@personal-1001.timer
```

- 默认每天 **北京时间 00:15**，随机错峰最多一分钟，与原半小时任务错开。需要改时间可用 `systemctl edit brewfs-nightly@personal-1001.timer`，在 `[Timer]` 下先用空的 `OnCalendar=` 清除原规则，再写带时区的新规则并重启 timer。启用开机补跑。
- 单次启动超时 45 分钟，失败后间隔 5 分钟重试，一小时内最多启动 6 次。两类任务共用同一个 `archive.lock`，避免同时拉取快照。只在一台机器调度同一卷。建议按 `last-nightly.json` 的 `started` 监控，超过 25 小时或连续失败告警。
- RDB 包含实例所有 DB。它不含网关控制面、对象桶、客户端未提交写入或本地恢复副本。需另外保管密钥、etcd 恢复材料和数据桶历史版本，联合验证前只报告元数据归档成功。

## 5. 本地验收

使用 Python 3.11 以上、Redis 7.2 以上、GnuPG 和可执行的 `etcd`。从仓库根目录运行以下命令。每轮仅启动独立临时目录和回环地址的测试进程。

```bash
python3 deploy/redis/test_ha.py -v
python3 deploy/redis/test_gateway_ha.py -v
```

验收应覆盖两个候选同时启动、网关被终止、旧进程暂停后恢复、失去 etcd 多数、主库和网关同时退出、写前和落盘后切换、拒绝重放未知写入、每日归档损坏与历史恢复。另使用[双挂载脚本](../../deploy/redis/test-winfsp.ps1)在两个专用 Windows 测试盘上核对锁和内容。故障回调必须等原测试进程确实退出，确认回调需要确认新网关已通过业务检查。单机测试不能代替生产多故障域、磁盘断电及大规模延迟验证。
