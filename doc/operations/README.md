# Operations Documents

This directory contains deployment, runtime, observability, and operator-facing
guidance. Keep user-facing operational behavior here instead of mixing it into
architecture or performance notes.

- [单机生产部署](redis-standalone.md) covers single Redis, lock recovery, systemd restarts, local session relay and independent backups.
- [Redis 服务端部署手册](redis-deployment.md) covers setup, Sentinel failover, scheduled backups and isolated restoration in Chinese.
- [主备网关与夜间归档](redis-gateway-ha.md) covers optional gateway failover, connection recovery and nightly snapshots.
- [redis-recovery.md](redis-recovery.md) describes private volumes, recovery objectives and a local restore drill.
- [trash-gc.md](trash-gc.md) covers deleted-file retention, WinFsp restore and migration policy.

- [configuration.md](configuration.md): runtime configuration and tuning knobs.
- [binary-deployment.md](binary-deployment.md): binary installation, systemd, and single-node deployment.
- [control-plane.md](control-plane.md): control-plane design and workflows.
- [manager.md](manager.md): versioned catalog lifecycle API without Kubernetes.
- [observability.md](observability.md): metrics, tracing, and visibility.
- [profiling.md](profiling.md): profiling workflow.
- [stats-tool.md](stats-tool.md): stats helper usage and design.
- [sdk.md](sdk.md): SDK usage notes.
- [Windows 客户端使用与运维指南](windows-client.md) covers installation, private drives, editing, upload recovery and troubleshooting in Chinese.
- [winfsp.md](winfsp.md): Windows native mounting through WinFsp: architecture, performance, and limitations.
- [winfsp-handoff.md](winfsp-handoff.md): WinFsp work handoff: environment, results, and known issues.
- [winfsp-upload-monitor.md](winfsp-upload-monitor.md): WinFsp upload monitoring, per-file status snapshots, and asynchronous cancel semantics.
- [winfsp-service.md](winfsp-service.md): running `brewfs-winfsp` as a persistent WinFsp service (registration, launchctl, autostart, recovery).
