# BrewFS 单机部署速查表

**一台 Linux 服务器，一个 Redis，文件存 RustFS 或 S3。** 进程异常退出时由 systemd 自动重启。整机损坏需从异机副本恢复，停机期间无法写入。单机模式无需 Sentinel、etcd 或 PostgreSQL。

## 1　部署与持久化

1. 按[安装步骤](https://github.com/Ivanbeethoven/brewfs/blob/dc1c1fb90827c7a9c9665d29242a1cda11092b23/doc/operations/redis-standalone.md#1-预备服务器和权限)准备 Redis 7.2+、Python 3.11+、GnuPG 和独立数据桶。示例卷 `personal-1001` 使用 `mode=standalone`。建议用带断电保护的镜像 SSD 和 UPS，给快照、AOF 重写留足内存和磁盘。
2. [首次登记](https://github.com/Ivanbeethoven/brewfs/blob/dc1c1fb90827c7a9c9665d29242a1cda11092b23/doc/operations/redis-standalone.md#2-首次登记与自启动)时，只有新空卷用 `--bootstrap` 和 `--init`。未登记的普通卷先停写、备份并核对身份，再按接管流程操作。日常重启不重新登记。
3. 保持 `appendonly yes`、`appendfsync always`、`aof-load-truncated no` 和 `maxmemory-policy noeviction`。网关通过 `WAITAOF 1 0 2500` 确认落盘，同步见证记录后才返回写入成功。AOF 异常或见证不符时停写排查，禁止清库或重建见证。
4. [Windows 客户端](https://github.com/Ivanbeethoven/brewfs/blob/dc1c1fb90827c7a9c9665d29242a1cda11092b23/doc/operations/windows-client.md#config)统一版本，通过加密隧道连接服务端转发器 `16379 → 网关 6380 → Redis 6379`。三端口仅监听服务器回环地址。按用户预建目录并用 `--subdir` 挂载，保持单写锁开启，每次挂载使用独立缓存。子目录仅限制视图，需要权限隔离时用独立卷和凭据。

## 2　定时异机备份

将独立备份存储挂到 `/srv/brewfs-backup`，按[备份步骤](https://github.com/Ivanbeethoven/brewfs/blob/dc1c1fb90827c7a9c9665d29242a1cda11092b23/doc/operations/redis-standalone.md#4-定时备份和恢复)给两个服务加挂载检查，防止掉盘后写入系统盘。两档均导出全实例 RDB，加密并校验上传结果。

| 任务 | 执行时间（北京） | 成功标记 | 建议告警 |
| --- | --- | --- | --- |
| archive | 每小时 00、30 分 | `last-archive.json` | 超过 45 分钟未成功 |
| nightly | 每天 00:15 | `last-nightly.json` | 超过 25 小时未成功 |

两档均随机延迟最多 60 秒。以管理员身份在 Bash 中先手动运行，确认两项本次运行均为 `success`、退出码 0，且标记 ID 与异机的同名 `.gpg`、`.json` 一致。

```bash
(
set -e
mountpoint -q /srv/brewfs-backup
systemctl start brewfs-archive@personal-1001.service
systemctl start brewfs-nightly@personal-1001.service
systemctl show brewfs-{archive,nightly}@personal-1001.service -p Id -p Result -p ExecMainStatus
cat /var/lib/brewfs/archive/personal-1001/last-{archive,nightly}.json
)
```

通过下方恢复验收后开启定时器。监控 AOF 写入、快照状态和磁盘余量。旧归档需另设保留策略。回收站默认永久保留。

```bash
systemctl enable --now brewfs-{archive,nightly}@personal-1001.timer
systemctl list-timers 'brewfs-*@personal-1001.timer'
```

## 3　上线验收与恢复

- **恢复演练**　Redis 归档只含元数据，不含文件内容和客户端待上传数据。另存对象桶历史版本、见证、配置及密钥。首次上线前和每月按[恢复流程](https://github.com/Ivanbeethoven/brewfs/blob/dc1c1fb90827c7a9c9665d29242a1cda11092b23/doc/operations/redis-standalone.md#4-定时备份和恢复)在隔离环境加载归档，配对同一时点的对象副本，用空缓存核对文件 SHA-256 和权限。记录可恢复时间点及耗时。磁盘损坏时只能恢复到最近可用的一致备份点。禁止用旧 RDB 直接覆盖线上 AOF。
- **写锁验收**　在测试卷上让两台电脑打开同一文件。第一台持写锁，第二台只能只读或收到共享冲突。重启测试网关后仍须互斥。等第一台关闭且上传完成，第二台应能接手。超时不强制解锁。
