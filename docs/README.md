# `boxd` 文档中心

欢迎查阅 `boxd` 项目文档。本目录（`docs/`）维护**与当前代码及实机部署严格同步**的操作手册、架构文档、接口参考与实测报告；原始 v1.2 设计基线保留在 [../boxd-docs/README.md](../boxd-docs/README.md)。

## 快速导航（按角色）

| 你的目标 | 推荐阅读 |
| :--- | :--- |
| **让 AI Agent 仅凭一份文档加入 Nexus 并使用 `boxd` 开发** | **[agent-quickstart.md](./agent-quickstart.md)** |
| **首次上手使用 `boxd`（创建/SSH/预热/MCP）** | [user-manual.md](./user-manual.md) |
| **理解系统架构、分层 Crate、隔离模型与设计决策** | [architecture.md](./architecture.md) |
| **对接 REST API、`cred-proxy`、SSE 或 26 个 MCP 工具** | [api-and-mcp-reference.md](./api-and-mcp-reference.md) |
| **从零部署、日常运维、排查故障、升级工具链镜像** | [operations-runbook.md](./operations-runbook.md) |
| **评估并行测试矩阵下热 Fork 与 ADR-003 隔离边界（#11）** | [hot-fork-evaluation.md](./hot-fork-evaluation.md) |
| **在国内网络下加速下载 / 选择镜像源** | [china-mirrors.md](./china-mirrors.md) |
| **核查设计文档 ↔ 代码 ↔ 实测验证状态** | [sync-changelog.md](./sync-changelog.md) |
| **查阅所有实机压测与验收数据** | [p0-validation-report.md](./p0-validation-report.md) |
| **查阅开源源码借鉴来源** | [p0-task1-reference-notes.md](./p0-task1-reference-notes.md) |

## 文档清单

| 文件 | 定位 | 内容摘要 |
| :--- | :--- | :--- |
| [README.md](./README.md) | 索引 | 本文件，文档中心入口与阅读路径 |
| [product-plan-v2.md](./product-plan-v2.md) | **v2 改进计划** | 基于 `boxd-r254-notes` 实测反馈（`B1`–`B12`）的根因定位、改进方案与验收标准 |
| [agent-quickstart.md](./agent-quickstart.md) | **Agent 单文档指南** | 自包含手册：安装 `nexus 0.6.11` → 长码入网 → 映射 `boxd-api`/`boxd-ssh` → 创建/上传/热编译/`cred-proxy`/MCP/排障 |
| [user-manual.md](./user-manual.md) | **用户手册** | 连接方式（Nexus / `/ui` / SSH / REST / MCP）、沙箱生命周期、项目配方与预热、分片上传、`sccache` 共享缓存、零泄露凭证注入、Agent 接入与 FAQ |
| [architecture.md](./architecture.md) | **项目架构文档** | L0 → L1 → L2 三层硬件隔离拓扑、7-Crate 分层职责、VM 状态机与 `Paused`/`Archived`（ADR-003）、`btrfs reflink` CoW 存储、`boxd-sccache-proxy` 命名空间缓存与双层防火墙模型 |
| [api-and-mcp-reference.md](./api-and-mcp-reference.md) | **接口与配置参考** | 全部 REST 端点（含镜像/缓存/成本/配额/TTL）、`boxd-cred-proxy` `/forward`、SSE 事件类型、26 个 MCP JSON-RPC 工具、`.boxd/*.toml` 项目配方规范、`boxd-server` 环境变量表 |
| [operations-runbook.md](./operations-runbook.md) | **部署与运维手册** | 从零重建 L0→L1→L2 步骤、systemd 服务管理、镜像构建（`dev-full-v1` / `android-build-v1`）与内存边界、`rustfs` 与 `boxd-sccache-proxy` 运维、安全 TTL 策略、Nexus 服务发布与常见故障排查 |
| [hot-fork-evaluation.md](./hot-fork-evaluation.md) | **#11 热 Fork 评估** | 结合 ADR-003 与 Firecracker `v1.19.0` 约束，定量对比跨 VM 内存快照热 Fork 与预热 `target/` 盘 CoW 冷启 Fork，给出并行测试矩阵推荐方案 |
| [china-mirrors.md](./china-mirrors.md) | 国内网络指南 | 实测可用与已淘汰镜像清单、直连 vs 代理规则、Cargo 镜像片段 |
| [sync-changelog.md](./sync-changelog.md) | 同步矩阵 | 设计基线 ↔ 代码/脚本 ↔ 实测验证状态追踪表 |
| [p0-validation-report.md](./p0-validation-report.md) | 实测报告 | L0/L1/L2 隔离、20x 冷启动、`btrfs` vs `ZFS`、`rustfs`、`nexus-next` 100% `sccache`、541ms/212ms 内存快照、3-Agent 并发 MCP 压测全记录 |
| [p0-task1-reference-notes.md](./p0-task1-reference-notes.md) | 源码精读 | `trailofbits/coop`、`e2b-dev/runtime`、`perplexityai/SPACE` 可复用模式记录 |

## 相关项目文件

- 根目录总览：[../README.md](../README.md)
- 原始 v1.2 设计基线：[../boxd-docs/README.md](../boxd-docs/README.md)
- 仓库接入 Skill：[../skills/boxd-onboarding/SKILL.md](../skills/boxd-onboarding/SKILL.md)
- 参考项目配方：[../.boxd/nexus-next.toml](../.boxd/nexus-next.toml)
