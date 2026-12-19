# `boxd` 架构与工程设计文档集（v1.2 开源验证加固版）

> **定位**：基于无公网 IP 的个人 Ubuntu 22.04 主机（L0）→ Ubuntu 24.04 Nested KVM 堡垒机（L1）→ Firecracker MicroVM 沙箱池（L2），打造私有版 InstaBox 与 Rust 共享热编译平台，全链路经 Nexus 私有 P2P 网格安全接入。  
> **版本基线**：v1.2（2026-12-19）——完整融合 `@grill-me` 六项产品定稿、红队对抗审查九项修复，以及 2026-12 GitHub 12 个开源项目源码深挖结论。

## 文档导航地图

| 编号 | 文档 | 核心内容 | 适用读者 |
| :--- | :--- | :--- | :--- |
| 00 | **本文件 (`README.md`)** | 全局定位、版本演进、依赖版本红线与文档索引 | 所有人 / Coding Agent 入口 |
| 01 | [PRD 与架构决策记录（ADR）](./01-prd-and-decisions.md) | 产品定位、6 项定稿决策、Non-Goals 与 ADR-001 ~ ADR-009 | 架构审查 / 需求对齐 |
| 02 | [三层隔离、Nexus 接入与纵深安全](./02-infrastructure-and-security.md) | L0/L1/L2 拓扑、双栈防内网穿透、MinIO RO IAM、tmpfs PAT 与 Phase 2 凭证代理 | 基础设施与安全落地 |
| 03 | [MicroVM 运行时、双 CoW 存储与休眠调度](./03-runtime-storage-and-scheduling.md) | `dev-full.ext4`、`CoWBackend`（ZFS vs btrfs）、`fsfreeze` 克隆、`AF_VSOCK` 与两级休眠防抖 | 运行时与存储实现 |
| 04 | [控制面 Rust 架构、API、MCP 与 SSE 控制台](./04-control-plane-api-and-mcp.md) | 分层 Workspace、幂等 Operation API、无状态 `/mcp` 与嵌入式 `/ui` | 后端与 Agent 接口开发 |
| 05 | [仓库探路适配与防盲区 Rust 极速编译](./05-onboarding-and-rust-build-cache.md) | Onboarding Skill、共享读/隔离写矩阵、`sccache >= 0.21.0` 配置与 `nexus-next` 配方 | 仓库接入与编译加速 |
| 06 | [实施路线图、开源证据矩阵与验证交接单](./06-roadmap-and-validation-handoff.md) | GitHub 2026 对比评分、P0/P1/P2 里程碑与 Coding Agent 4 项实测任务单 | 项目排期与 Spike 实测 |

## 架构演进摘要（v1.0 → v1.1 → v1.2）

- **v1.0（初始方案）**：确立 L0 → L1 → L2 三层嵌套虚拟化、无公网 IP Nexus 私有接入、Repo-Driven 自动适配与 6 项核心产品决策（详见 [01-prd-and-decisions.md](./01-prd-and-decisions.md)）。
- **v1.1（红队对抗加固）**：完成 9 项安全与稳定性修复——MinIO `sccache` 读写分离防投毒、单仓 Fine-Grained PAT 注入 `tmpfs /run/secrets`、L0 双栈封内网 + Nexus 单向受限 ACL、合并单一只读 `dev-full.ext4`、克隆改走纯磁盘 CoW 冷启动、两级休眠降级 + LRU 5 分钟防抖、Phase 1 砍掉过度设计。
- **v1.2（GitHub 源码验证升级）**：基于对 `perplexityai/SPACE`、`e2b-dev/runtime`、`superradcompany/microsandbox`、`trailofbits/coop`、`opensandbox-group/OpenSandbox`、`firecracker-microvm/firecracker` 与 `mozilla/sccache` 的一手源码核查，新增 5 项关键加固：
  1. **版本红线锁定**：强制 Firecracker `>= v1.19.0` 与 `sccache >= v0.21.0`（见下表）。
  2. **`sccache` 只读双保险**：MinIO RO 策略补全必选的 `s3:ListBucket`，Guest 强制注入 `SCCACHE_S3_RW_MODE=READ_ONLY` 与 `SCCACHE_ALLOW_INCREMENTAL=cache`（详见 [05-onboarding-and-rust-build-cache.md](./05-onboarding-and-rust-build-cache.md)）。
  3. **双 CoW 存储抽象**：抽象 `CoWBackend` Trait，明文禁止在 ZFS 上做 `sparse` 块差分，并纳入零 ARC 内存开销的 `btrfs reflink`（`SPACE` 方案）参与 P0 压测拍板（详见 [03-runtime-storage-and-scheduling.md](./03-runtime-storage-and-scheduling.md)）。
  4. **网络纵深补丁**：防火墙补充阻断 DoT（TCP/UDP 853）与云元数据段 `169.254.169.254/32`，并规划预创建 `netns` 池优化冷启动耗时（详见 [02-infrastructure-and-security.md](./02-infrastructure-and-security.md)）。
  5. **Phase 2 SOTA 凭证演进**：明确 Phase 2 借鉴 `trailofbits/coop` 的 `coop-proxy` 模式实现宿主机侧轻量凭证代理，让真实 PAT 永不进入 Guest 内存（详见 [02-infrastructure-and-security.md](./02-infrastructure-and-security.md) 与 [06-roadmap-and-validation-handoff.md](./06-roadmap-and-validation-handoff.md)）。

## 全局组件版本红线（v1.2 基线）

| 组件 | 最低锁定版本 | 锁定原因（源码/Issue 依据） |
| :--- | :--- | :--- |
| **Firecracker** | `>= v1.19.0` | 修复 `VMGenID` HID（#5760）、`vsock_override`（#5323）、pause/resume 后 `vsock` RX 静默（#6100）、`kvmclock` 跳变及 Linux 6.18+ 宿主 20–50ms 启动回归，支持快照加载覆盖块文件 |
| **sccache** | `>= v0.21.0` | 修复 `v0.16.0` 多级缓存 S3 只读导致本地盘变只读（#2773）；新增 `SCCACHE_ALLOW_INCREMENTAL=cache`（#3020）、Rust `SCCACHE_BASEDIRS`（#2918）、`OUT_DIR` 剥离（#3051）与 ThinLTO 缓存（#3045） |
| **L1 宿主机 OS** | Ubuntu 24.04 LTS Server | 原生支持较新 Linux 内核（6.8+）、ZFS 2.2 / btrfs 工具链与 `io_uring` |
| **Linux `vsock` 边界** | 6.18.52+ / 7.1+ 最佳 | Firecracker Discussion #5781 指出旧内核 `tokio-vsock` 吞吐受限；大文件与产物传输强制走块设备或 HTTP，不走 `vsock` |

## 推荐阅读与执行路径

- **如果你要评审整体架构与决策合理性**：按顺序阅读 `01` → `02` → `03` → `05`。
- **如果你是 Coding Agent 准备启动 P0 可行性验证**：直接跳至 [06-roadmap-and-validation-handoff.md](./06-roadmap-and-validation-handoff.md) 执行 4 项验证任务单，按需回查 `02`、`03`、`05` 中的具体配置与约束。
