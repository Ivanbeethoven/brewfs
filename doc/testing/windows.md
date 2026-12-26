# Windows 文件系统回归与压力测试

Linux 的 xfstests 主要检查 POSIX 和 Linux 文件系统行为。Windows 上建议组合三类检查。下面只针对独立的空测试卷，不能在包含用户文件的目录执行。

| 工具 | 检查内容 | 范围 |
| --- | --- | --- |
| [BrewFS 双挂载脚本](../../deploy/winfsp/) | 跨端可见性、独占写、只读、锁交接、删除、替换、ACL、截断 | BrewFS 的实际使用流程 |
| [WinFsp 官方发行包](https://github.com/winfsp/winfsp/releases) 中的 winfsp-tests | Win32 文件、目录、共享、读写与字节范围锁语义 | 按驱动版本选择相匹配的测试包，使用外部模式 |
| [Microsoft DiskSpd](https://github.com/microsoft/diskspd/releases) | 可重复的读写负载、吞吐量和延迟分布 | 不检查应用数据是否正确，另做哈希与恢复核对 |

## 1. 固定输入并重复业务检查

准备两份独立客户端缓存，同一份隔离元数据、同一测试桶和相同的文件锁策略。把两个进程分别挂载到 X 和 Y，保留默认的单写者限制。若两端不是同一卷，先修正挂载再运行。使用 PowerShell 7，从仓库根目录执行。测试子目录和文件使用唯一名称。请保留各轮日志，失败时不要自动删除现场。

```powershell
$ErrorActionPreference = 'Stop'
foreach ($round in 1..3) {
    $a, $b = 'X:\', 'Y:\'
    if ($round % 2 -eq 0) { $a, $b = $b, $a }
    .\deploy\winfsp\test-peer-writers.ps1 -Root $a -PeerRoot $b -Rounds 10
    .\deploy\winfsp\test-rename.ps1 -Root $a -PeerRoot $b -Rounds 5
    .\deploy\winfsp\test-replace.ps1 -Root $a -PeerRoot $b -CheckPersistentAcl
    .\deploy\winfsp\test-inheritance.ps1 -Root $a -PeerRoot $b
    .\deploy\winfsp\test-file-operations.ps1 -Root $a -PeerRoot $b -CheckConcurrentWrites
}
```

单机进程恢复另按[单 Redis 验收](../operations/redis-standalone.md#checks)执行。记录进程退出时间、入口重新可用时间和客户端观察到的结果。检查另一端不能写入、原句柄可继续保存、关闭后另一端可接手。拦截第二个写者时共享冲突与普通 I/O 错误要分开计数。

### 两台电脑同时争写同一个文件

两台电脑都要用同版本 WinFsp 客户端、同一 Redis 卷和数据桶、独立缓存，并保持默认的 `BREWFS_WINFSP_SINGLE_WRITER=1`。两端都要有读写权限。可以让 A 挂整卷，B 用 `--subdir /team/project` 挂已建好的子目录。下面两个路径必须指向同一测试目录。

分别在两台电脑的 PowerShell 7 中从仓库根目录执行。A 先生成并告知 B 本轮 ID，B 在 120 秒内启动。每次重测换新 ID。

```powershell
# 电脑 A
$id = [guid]::NewGuid()
Write-Host "RunId $id"
.\deploy\winfsp\test-shared-writers.ps1 -Role A -Root 'X:\team\project' -RunId $id -TimeoutSeconds 120
```

```powershell
# 电脑 B
$id = [guid](Read-Host '输入 A 显示的 RunId')
.\deploy\winfsp\test-shared-writers.ps1 -Role B -Root 'Y:\' -RunId $id -TimeoutSeconds 120
```

每轮两端竞争同一文件，只有一端能取得写句柄。另一端应收到 Windows 共享冲突（错误 32），以只读方式打开后能读到刚提交的内容。原写入端关闭后，双方交换角色再查一次。两边都显示 `PASS`、`first_wins` 之和等于轮数才算通过。超时、权限不足和普通 I/O 错误均算失败。脚本会保留独立的 `brewfs-writers-<ID>` 测试目录，供排查后在隔离卷中清理。

写锁跟随打开的文件句柄。应用需要主动以只读方式重开。只在保存时打开文件的编辑器仍可能同时保留两份草稿，详见[多人编辑和托盘](../operations/windows-client.md#locks)。

### 编辑器关闭读句柄后的旧稿保护

使用两份独立的 Redis 测试挂载，在一台电脑的 PowerShell 7 中运行。以下命令的 `-Mount` 是第一个挂载的实际盘符，两个根目录指向同一测试目录。

```powershell
$exe = 'C:\BrewFS\brewfs-winfsp.exe'
& $exe tray --self-test
.\deploy\winfsp\test-save-conflicts.ps1 -Root 'X:\' -PeerRoot 'Y:\' -Mount X: -Exe $exe
```

脚本检查同长度修改、连续重试、临时文件替换、带备份和不带备份的 `ReplaceFileW`、删除、改名和同名换 inode。确认旧稿被拒绝时原件和临时文件内容均保留，托盘数据包含文件名及 `version_conflict`。另存副本、重新读取后保存、本人刷盘后再开写句柄和不重读原件连续调用 `ReplaceFileW` 应成功。对端随后再次修改时，旧稿仍应被拒绝。测试只检查通知数据和离线模型，桌面通知还受 Windows 的显示策略影响。

## 2. 经审核的 WinFsp 外部用例

官方说明提醒该工具可能导致进程挂起或数据损坏。使用可重建的隔离测试机，按发布页 SHA-256 核对工具。只在一次性空子目录打开 `--external`，不要运行其默认的内部模式。用 `--list` 查看可选项。避免在包含其他文件的目录运行枚举测试，部分用例对目录内容有精确断言。

```powershell
$ErrorActionPreference = 'Stop'
$suite = 'C:\BrewFS-test\winfsp-tests-x64.exe'
$env:Path = "${env:ProgramFiles(x86)}\WinFsp\bin;$env:Path"
$work = Join-Path 'X:\' ('compat-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
Push-Location -LiteralPath $work
try {
    & $suite --external --list
    & $suite --external --resilient create_test
    if ($LASTEXITCODE) { throw "WinFsp exit $LASTEXITCODE" }
} finally { Pop-Location }
```

重复时换一个新的空目录。可分别选择 `rdwr_cached_test`、`rdwr_cached_append_test`、`rdwr_writethru_test`、`flush_test`、`lock_cached_test`、`lock_noncached_test`、`rename_test` 和 `querydir_test`。多项一起执行时首个断言失败会终止当前进程，后面未执行的项目不能算通过。记录工具版本、驱动、可执行文件哈希、命令、退出码和首个失败断言。目录测试可能需要创建数百个文件，应给大目录测试单独留时间。用相同用例在临时 NTFS 目录比对时也要用空目录。保留不同文件系统的实际语义差异。

## 3. 短时压力与内容校验

示例覆盖 64 KiB 随机读取、30% 随机写入的混合负载和顺序写。每组 2 个线程、每线程 2 个未完成请求，预热 1 秒，计量 6 秒，冷却 1 秒。只对新建的同一个 32 MiB 文件施加负载。先确认两个盘符均为测试盘。测试文件保留以供清缓存后的复验。

```powershell
$ErrorActionPreference = 'Stop'
$diskspd = 'C:\BrewFS-test\diskspd\amd64\diskspd.exe'
$name = 'bench-' + [guid]::NewGuid().ToString('N') + '.bin'
$path = Join-Path 'X:\' $name
$peer = Join-Path 'Y:\' $name
$stream = [IO.File]::Open($path, 'CreateNew', 'Write', 'None')
try {
    $rng = [Random]::new(1439)
    $buf = [byte[]]::new(1MB)
    foreach ($n in 1..32) { $rng.NextBytes($buf); $stream.Write($buf) }
    $stream.Flush($true)
} finally { $stream.Dispose() }
foreach ($workload in @('-w0 -r64K', '-w30 -r64K', '-w100 -si')) {
    $params = $workload.Split(' ')
    & $diskspd -d6 -W1 -C1 -b64K -t2 -o2 -Su -L @params $path
    if ($LASTEXITCODE) { throw "DiskSpd exit $LASTEXITCODE" }
    if ((Get-FileHash -LiteralPath $path).Hash -ne (Get-FileHash -LiteralPath $peer).Hash) {
        throw "Peer content mismatch for $name"
    }
}
```

`-Su` 关闭 Windows 软件缓存，BrewFS 仍可命中自身缓存。短测试只能发现异常或对比同条件下的行为。正式评估要独立运行每种负载，扩大工作集并延长计量，记录反复测试的吞吐、P50/P95/P99、上传积压、落盘时间、失败副本和服务资源使用情况。清空上传积压后用全新缓存重读，必要时从独立备份核对。不要把短测的缓存命中速度当成对象存储或生产磁盘的速度。
