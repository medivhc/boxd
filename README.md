# `boxd` — 私有版 InstaBox + Rust 共享热编译沙箱平台

基于 `boxd-docs/`（v1.2 设计基线）搭建的 L0 → L1 → L2 三层硬件隔离沙箱平台与分层 Rust 控制面。

## 本机缩配与国内网络基线

当前部署目标为个人开发机（Ubuntu 20.04.6 LTS，16 vCPU / 15 GiB RAM / 321G 可用 NVMe，`kvm_intel nested=Y`）：
- **L0 宿主机（保持干净）**：仅运行 `qemu-kvm`/`libvirt` 与双栈 `nftables`（`boxd_l0_guard`）。`nftables` 的 `input` 链仅允许 DHCP/DNS 回 L0，`forward` 链封锁 RFC1918、`172.168.0.0/16`、CGNAT、IMDS、IPv6 ULA/链路本地及 DoT 853，仅放行单点代理 `10.144.144.3:7897`。
- **L1 隔离堡垒 VM（`boxd-l1`，Ubuntu 24.04 LTS）**：缩配至 `8 vCPU` / `6144 MiB RAM` / `30G qcow2` 系统盘 + `120G` 稀疏 `raw` 数据盘（`cache=none, io=native` 兼容 Ubuntu 20.04 libvirt 6.0），APT 使用清华镜像源。
- **L2 Firecracker MicroVM**：锁定 `firecracker >= v1.19.0`、`sccache >= v0.21.0`，默认 `4 vCPU` / `2048 MiB RAM`。

## 目录结构

```text
boxd/
├── Cargo.toml
├── crates/
│   ├── boxd-foundation/     # L10: Firecracker 配置/版本红线、vsock 握手、CoWBackend (btrfs/zfs/mock)
│   ├── boxd-domain/         # L20: boxd-project.toml 解析与指纹、VM 状态机、LRU 5m 防抖、编译信号量
│   ├── boxd-store/          # L30: SQLite (sqlx) 幂等操作表、VM/快照/租约、每 VM 最近 200 条 exec 日志
│   ├── boxd-api/            # L40: Axum REST、无状态 POST /mcp、SSE /v1/events/stream、内置 /ui
│   ├── boxd-server/         # L50: 仅绑定 127.0.0.1:7420，单一静态 Bearer Token 鉴权
│   └── boxd-guest/          # Guest Agent (AF_VSOCK :5000 / TCP 测试回退)
├── scripts/
│   ├── l0-setup-nftables.sh # L0 双栈防火墙（含代理白名单与 input 链防护）
│   ├── l0-provision-l1.sh   # 创建 virbr-boxd 与 boxd-l1 Ubuntu 24.04 VM
│   ├── l1-bootstrap.sh      # 在 L1 安装 Firecracker v1.19.0 / sccache v0.21.0 / rustfs / btrfs / zfs / nexus
│   ├── l1-build-guest-rootfs.sh # 构建含 boxd-guest 与 /sbin/boxd-init 的 128M 只读 ext4
│   ├── p0-task2-fc-smoke.sh # P0 任务 2：嵌套 KVM 20x 冷启动压测
│   ├── p0-task3-rustfs-iam-test.py # P0 任务 3：rustfs 只读桶防投毒与 sccache 100% 命中
│   └── p0-task4-cow-bench.sh    # P0 任务 4：btrfs reflink vs ZFS zvol 对比
├── .boxd/nexus-next.toml    # medivhc/nexus-next 参考配方
├── skills/boxd-onboarding/  # Phase 1 仓库探路 Onboarding Skill
├── docs/                    # 实测报告、国内镜像与文档代码同步矩阵
│   ├── sync-changelog.md    # 设计文档 ↔ 代码/脚本 ↔ 实测状态同步表
│   ├── china-mirrors.md     # 国内可用/淘汰镜像与直连 vs 代理实测清单
│   ├── p0-task1-reference-notes.md
│   └── p0-validation-report.md
└── boxd-docs/               # 原始 v1.2 架构与设计文档
```

## 文档索引（与代码保持同步）

- [文档与代码同步状态矩阵](./docs/sync-changelog.md)
- [国内镜像与下载加速实测清单](./docs/china-mirrors.md)
- [P0 实测验证记录](./docs/p0-validation-report.md)
- [P0 任务 1 开源源码模式提炼](./docs/p0-task1-reference-notes.md)

## 快速启动

```bash
# 1. 本地单元测试（控制面与基础库）
cargo test --workspace

# 2. 启动本地控制面（仅监听 127.0.0.1:7420）
export BOXD_API_TOKEN="your-static-token"
export BOXD_STORAGE_BACKEND="mock"   # L1 生产用 btrfs 或 zfs
export BOXD_DATABASE_URL="sqlite:///home/xiangcui/boxd/boxd.db?mode=rwc"
cargo run -p boxd-server
```

## 鉴权与安全说明

- 控制面采用单一静态 Bearer Token（`BOXD_API_TOKEN`），同时接受 `Authorization: Bearer <token>` 与 `X-API-Key: <token>`。
- 所有本地凭据保存在被 `.gitignore` 忽略的 `.env`（权限 `600`）中，切勿提交到 Git。
- 详细架构决策见 [boxd-docs/README.md](./boxd-docs/README.md)。
