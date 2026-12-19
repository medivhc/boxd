# `boxd` — 私有版 InstaBox + Rust 共享热编译沙箱平台

基于 `boxd-docs/`（v1.2 设计基线）搭建并实机验证的 L0 → L1 → L2 三层硬件隔离沙箱平台与分层 Rust 控制面。**全部三个阶段（1.1–3.3）均已部署至 `boxd-l1` 并完成 `Runtime-verified` 端到端验证。**

## 核心实测指标

| 指标 | 实测结果 |
| :--- | :--- |
| L2 冷启动（Firecracker `v1.19.0`, 20x） | `p50 = 975 ms` / `p95 = 1029 ms`（含 4-TAP 预创建池） |
| CoW 磁盘快照 / Fork（`btrfs reflink`） | 快照 **`16 ms`** / 2x Fork **`26 ms`**（内存增幅 `+43 MiB`） |
| 同 VM `zstd` 内存快照休眠 / 热恢复 | 休眠 **`541 ms`**（512 MiB → **17 MiB**）/ 热恢复 **`212 ms`**（`tmpfs` 保留） |
| `medivhc/nexus-next` 跨机 `sccache` | Warmup `62.1s` → 独立无凭据 RO L2 **`26.7s`**（**`87/87` = `100.00%` 命中**，`0` 错误） |
| 动态 `boxd-ssh` (`scp -P 2222`) | **`28.9–37.4 MB/s`** |
| 3-Agent 并发 MCP 压测（含 Fork 共 4 L2） | 总耗时 **`4.77 s`**，全部投毒 `403`，残留 TAP **`0`** |

## 文档中心（从这里开始）

- **[文档导航中心 (`docs/README.md`)](./docs/README.md)**
- **[Agent 单文档接入指南 (`docs/agent-quickstart.md`)](./docs/agent-quickstart.md)** — 仅凭一份文档加入 Nexus 并使用 `boxd` 开发
- **[用户手册 (`docs/user-manual.md`)](./docs/user-manual.md)** — 连接、`/ui` 控制台、生命周期、SSH/SCP、文件上传、热编译、凭证代理与 MCP 上手
- **[项目架构文档 (`docs/architecture.md`)](./docs/architecture.md)** — L0/L1/L2 拓扑图、6-Crate 分层、状态机、`btrfs` 与安全模型
- **[REST API / `cred-proxy` / MCP 参考 (`docs/api-and-mcp-reference.md`)](./docs/api-and-mcp-reference.md)** — 全量接口、11 个 MCP 工具与环境变量表
- **[部署、运维与排障手册 (`docs/operations-runbook.md`)](./docs/operations-runbook.md)** — 从零重建、发布升级、DNS 坑点、Nexus ACL 与常见故障排查
- [国内镜像与下载加速清单](./docs/china-mirrors.md) · [文档与代码同步矩阵](./docs/sync-changelog.md) · [实测验证报告](./docs/p0-validation-report.md) · [P0 开源源码精读](./docs/p0-task1-reference-notes.md)

## 目录结构

```text
boxd/
├── Cargo.toml
├── crates/
│   ├── boxd-foundation/     # L10: Firecracker 配置/api.sock、vsock、TAP 池、zstd 内存快照、CoWBackend、cred_proxy
│   ├── boxd-domain/         # L20: .boxd/*.toml 解析与指纹、VM 状态机、两级休眠策略、BuildSemaphore
│   ├── boxd-store/          # L30: SQLite (sqlx) 幂等操作表、VM/快照/租约、最近 200 条 exec 日志
│   ├── boxd-api/            # L40: Axum REST、异步 Warmup、流式分片上传、无状态 /mcp、SSE、嵌入式 /ui
│   ├── boxd-server/         # L50: 控制面 (:7420)、cred-proxy (:7421)、动态 boxd-ssh (:2222)、60s 回收器
│   └── boxd-guest/          # Guest Agent (AF_VSOCK :5000)
├── deploy/                  # L1 systemd 服务模板（boxd-server / rustfs / boxd-l2-net）
├── scripts/                 # L0/L1/镜像构建与 P0 验收脚本
├── .boxd/nexus-next.toml    # medivhc/nexus-next 参考项目配方
├── skills/boxd-onboarding/  # 仓库探路 Onboarding Skill
├── docs/                    # 完整用户手册、架构、API/MCP、运维与实测文档
└── boxd-docs/               # 原始 v1.2 架构设计基线
```

## 快速启动（本地开发 / 测试）

```bash
# 1. 运行全量单元测试（12/12 PASSED）
cargo test --workspace

# 2. 本地 Mock 模式启动控制面（仅绑定 127.0.0.1:7420）
export BOXD_API_TOKEN="your-static-token"
export BOXD_STORAGE_BACKEND="mock"
export BOXD_RUNTIME_MODE="mock"
export BOXD_DATABASE_URL="sqlite:///home/xiangcui/boxd/boxd.db?mode=rwc"
cargo run -p boxd-server
```

连接 L1 生产实例（`boxd-l1`）与完整操作示例请见 [用户手册](./docs/user-manual.md)。

## 鉴权与安全说明

- 控制面采用单一静态 Bearer Token（`BOXD_API_TOKEN`），同时接受 `Authorization: Bearer <token>` 与 `X-API-Key: <token>`。
- 所有本地凭据保存在被 `.gitignore` 忽略的 `.env`（L0）及 `/etc/boxd/*.env`（L1，权限 `0600`），切勿提交到 Git。
- L2 → L1 `cred-proxy`（`172.16.0.1:7421`）限制域名与路径前缀，经 `curl --config -` stdin 注入真实 Token，永不进入 L2 内存或进程 `argv`。
- **用户侧待办**：在 Nexus 管理节点 `anchor` 上为 `boxd-l1`（ID `a7c0c745`）配置单向受限 ACL（允许入站访问 `boxd-api` / `boxd-ssh`，禁止 `boxd-l1` 主动访问其他设备或 `exec`）。
