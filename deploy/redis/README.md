# BrewFS 的 Redis 部署

**单服务器**请使用[单 Redis 生产模式](../../doc/operations/redis-standalone.md)和[独立配置](standalone.example.json)。只需要一个本地 Redis 和一个网关，可同机启用会话转发。无 Sentinel 或 etcd 依赖。运行 `python3 deploy/redis/test_standalone.py -v` 验收。

## 多节点部署

需要两个网关候选自动接管，或在每天北京时间 00:15 独立备份时，请按[主备网关与夜间归档指南](../../doc/operations/redis-gateway-ha.md)部署。两项功能都要单独启用。

这是一套按卷启用的 Linux 后端。挂载仍使用原来的 Redis 参数。默认部署不会自动改变。

从零部署、已有卷接管、systemd 模板、监控和隔离恢复请按[服务端部署手册](../../doc/operations/redis-deployment.md)操作。

## 什么时候可以继续写

只允许受管的 BrewFS 挂载进程和受信任的后台任务访问写入口。每个卷都需要
**一个活动入口、一份独立持久化的确认记录、固定的三台数据节点和三个 Sentinel**。
所有挂载、后台 GC、会话、读请求和写锁都经过同一入口。禁止旧客户端继续直连数据节点，
禁止从入口机器的快照复制出第二个活动入口。进程锁只能防止共享同一个状态目录的进程同时运行。

- 每个数据节点启用 AOF、每次写入同步落盘、RDB 和禁止淘汰。写入口确认出自至少两个
  Sentinel 的主库和配置代次，并执行 `CKQUORUM`、角色与持久化检查。普通运行中缓存检查结果
  至多半秒。每次变更前仍会核对 Redis 上的提交标记。
- 写入口以一个事务提交客户端命令和随机提交标记。原来通过 MULTI/EXEC 发送的命令仍在同一批事务内。
  下一个可能出现的标记在发送前持久化到独立目录。收到 Redis 结果后，在同一连接执行
  `WAITAOF 1 1 2500`，确认主库与至少一个副本落盘并同步本地确认记录后再返回成功。
  这是对已确认的 Redis 变更的保护。普通客户端缓存写入、尚未上传的文件、对象存储损坏和多盘
  同时丢失有不同的恢复要求。
- 切换期间先停止转发。多数派确认新主、代次未倒退、提交标记匹配最近确认值或唯一待确认值，
  并且新主与副本重新确认落盘后恢复。读取和写前检查可以重试，结果未知的变更不自动重放。
  如果原来已拿到命令结果但确认被打断，只有新主保留同一标记时才能沿用该结果。
  超时、落后主库、配置异常或确认记录丢失时拒绝服务。要先核验状态和数据，禁止通过重新初始化绕过保护。
- 入口对命令串行处理以保持顺序，提供 BrewFS 所用的 RESP2 命令子集，单帧上限 64 MiB。
  需要额外的同步写和复制往返。大量小文件工作负载要先测吞吐和 P99。
  单机模式跨机接管仍需先隔离原进程并保留原见证。启用 `gateway_ha` 后，两个候选通过独立 etcd 仲裁并在 Redis 端隔离旧写者。
  不能在任意分区、强制改写或全站丢失下承诺零损失。
- 此模式下仍有文件锁的会话不会仅因长时间缺失心跳而被后台清理。正常关闭文件会解锁。
  如果持有者崩溃，先隔离旧进程并收集本机写回目录，核实所有选主与提交记录后再由管理员处理遗留锁。
  不要批量清除会话或把超时报错当作解锁。普通 Redis 卷的会话过期策略保持不变。

## 创建卷或迁移

使用 Python 3.11 以上、同一维护版本的 Redis 7.2 以上服务端和工具，以及 GnuPG。
S3 归档还需要支持 `--aws-sigv4` 的 curl。将本目录安装在 `/opt/brewfs/redis`。
每个故障域各运行一个 Redis 和一个 Sentinel，位置使用固定 IPv4 地址。
各端配置参考 [volume.example.json](volume.example.json)。所有路径使用绝对路径。

1. 新建独立的持久盘目录，归运行账户所有。节点的 `root`、入口的 `state` 和归档的
   `archive_state` 分开分配，限制访问并避免共用满盘风险。确认 fsync 和断电保护有效。
   为每个卷配置独立对象桶，物理内存需留出 fork 写时复制与复制缓冲余量。
2. 每个密钥文件只放一个值，例如独立生成的 32 字节随机值的十六进制表示。主从共用
   `redis_file`，Sentinel 另用 `sentinel_file`，下游可用 `client_file`。仅向各进程提供实际
   需要的密钥。入口支持标准 AUTH，禁止把含口令的 URL 放在可见日志或命令行中。
   传输使用隔离加密网络或受控隧道。服务端本身提供普通 TCP，入口允许 BrewFS 所需的 Lua，
   只适合受信任的程序。不能把它作为不同用户的权限隔离层。
3. 配置卷名、三个数据端点、三个哨兵端点、数据库号、内存限制和本机监听地址。
   从空节点启动时，按数组下标在各节点运行以下命令。下例是第一个故障域。
   每个命令是独立的前台进程。第一次启动才传 `--bootstrap`，以后由进程管理器去掉该参数重启。
   Redis 和 Sentinel 会把选主后的拓扑写回各自的 `redis.conf`，保留这些文件。

```sh
cd /opt/brewfs/redis
cfg=/etc/brewfs/redis/personal-1001.json
python3 node.py "$cfg" nodes 0 /var/lib/brewfs/data-1001 --bootstrap
python3 node.py "$cfg" sentinels 0 /var/lib/brewfs/sentinel-1001 --bootstrap
```

4. 选主和同步完成后，新空卷执行一次 `python3 gateway.py "$cfg" --init`。
   接管已有普通卷时先做全量备份，停止所有写者和 GC、核实上传排空，断开旧入口。
   配置好所有数据节点持久化和复制。使用 `python3 gateway.py "$cfg" --adopt RUN_ID`，
   把 RUN_ID 替换为核实过的主库 `INFO server` 中的 run_id。只适用于未标记、已有根 inode
   且无会话的普通卷。不能给旧目录运行节点初始化，也不能给已启用网关的卷重建确认记录。
5. 启动 `python3 gateway.py "$cfg"`，把所有已升级客户端的 `--meta-url` 设为同一个入口，
   例如经本机隧道访问 `redis://127.0.0.1:6380/0`。使用非零 DB 时必须指定对应数据库号。
   数据库号用于选择已有数据，整个实例仍属于一个卷。确认跨端写锁、读取、提交、重启以及对象桶映射后开放写入。

## 定时备份和恢复

为备份进程配置独立目录、`encryption_file`、`signing_file` 和目标。密钥独立离线备份。
S3 的 `credentials_file` 格式为 `access-key:secret-key`。目标是启用版本保护的独立备份桶，
使用 HTTPS，单个密文对象须符合单次 PUT 限制。也可以删除整个 `s3` 配置项，
改用 `archive_dir` 指向已挂载的独立备份盘。先核实挂载，预留快照、密文和回读文件所需的空间。

```sh
python3 archive.py "$cfg"
python3 archive.py "$cfg" --restore BACKUP_ID --output /srv/restore/new.rdb
```

备份从追上主库的副本生成全实例 RDB，校验期间的复制历史与选举代次，运行 `redis-check-rdb`，
用 GnuPG 加密。密文和带 HMAC 的清单均上传并读回核对 SHA-256 后，原子更新
`archive_state/last-archive.json` 并打印 BACKUP_ID。该标记与 `archive.lock` 位于同一目录。
旧配置未指定 `archive_state` 时，两者都放在 `state` 下。切换到独立目录后，旧标记不再更新，
请同步调整监控路径，保持网关见证目录的原有权限。

恢复会独立验证清单、密文、明文和 RDB 格式，
仅创建新文件，不写回运行中的 Redis。恢复目录必须仅供管理员访问。

将 [service](brewfs-archive@.service) 和 [timer](brewfs-archive@.timer) 放入 systemd 单元目录。
预建专用 `brewfs-backup` 账户，提供可写的独立 `archive_state` 和只读配置及归档密钥。
先以同一用户运行一次备份和离线恢复。启用命令如下。

```sh
systemctl daemon-reload
systemctl enable --now brewfs-archive@personal-1001.timer
systemctl list-timers brewfs-archive@personal-1001.timer
```

每半小时触发一次，增加至多一分钟错峰。关机错过的任务在启动后补执行一次。
失败时隔两分钟重试，15 分钟内最多三次启动。监控 `archive_state/last-archive.json`
（旧配置为 `state/last-archive.json`）的更新时间及服务日志，
超过 45 分钟预警、60 分钟告警。默认不自动删除归档、历史对象或回收站记录。
归档范围为元数据。历史文件恢复还需匹配对象版本、上传进度和分配计数器，
按[恢复设计](../../doc/operations/redis-recovery.md)在隔离的新卷中核对，禁止旧 RDB 直接写原桶。

## 本地演练

```sh
python3 deploy/redis/test_ha.py -v
```

测试使用临时目录、本机随机端口、三个真实数据进程和三个真实 Sentinel。
只停止自己启动的进程。它覆盖持久化准入、选举、旧主加入、写入确认中断、归档校验与独立恢复。
[Windows 跨端脚本](test-winfsp.ps1) 使用两个挂载同一测试卷的独立 WinFsp 进程。
在 PowerShell 7 中提供 `-Root X:\`、`-PeerRoot Y:\` 和两个只作用于隔离环境的脚本块。
`-StopTestPrimary` 记录原主库并等待它真正退出，`-ConfirmNewPrimary` 在新主库确认后
返回布尔值。脚本核对切换期间的共享冲突、原句柄继续写入、另一端接手和内容哈希。
失败时保留测试文件供排查。多机断电、存储介质故障、真实生产配置的可恢复时间仍需在部署环境验收。
