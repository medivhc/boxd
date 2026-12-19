# 01. 产品需求定义（PRD）与架构决策记录（ADR）

> 导航：[总览](./README.md) | **01 PRD & ADR** | [02 隔离与安全](./02-infrastructure-and-security.md) | [03 运行时与存储](./03-runtime-storage-and-scheduling.md) | [04 控制面与 MCP](./04-control-plane-api-and-mcp.md) | [05 适配与编译缓存](./05-onboarding-and-rust-build-cache.md) | [06 路线图与验证](./06-roadmap-and-validation-handoff.md)

## 1. 一句话定位与核心价值

把一台无公网 IP 的普通 Ubuntu 22.04 个人电脑，通过三层硬件虚拟化安全改造成**“私有版 InstaBox + 分布式热编译机”**：给定任意 Git 仓库地址，由 Coding Agent 在临时沙箱探路生成确定性构建配方 `boxd-project.toml` 并完成依赖预热；随后你的任意 AI Agent 经 Nexus 私有 P2P 网格随时领走一台**秒级就绪、底层共享编译缓存、逻辑完全隔离**的独立开发沙箱。

## 2. 六项定稿产品决策（D1–D6）

| 编号 | 决策维度 | 定稿方案（v1.2） | 明确取舍 | 详细落地文档 |
| :--- | :--- | :--- | :--- | :--- |
| **D1** | **产品定位** | **个人极客武器**（单管理员、多设备、多并行 Agent；代码分层不堵死未来开源） | 砍掉多租户、计费与团队 RBAC，全力打磨稳定性、速度与零运维体验 | [04 控制面与 MCP](./04-control-plane-api-and-mcp.md) |
| **D2** | **主工作流** | **沙箱即主战场（Git 驱动）**，底层保留并行文件/Patch 推送接口 | Agent 在沙箱内拉分支、改代码、编译测试、推分支；保留本地同步扩展口 | [04 控制面与 MCP](./04-control-plane-api-and-mcp.md) |
| **D3** | **仓库适配** | **Agent 探路生成确定性配方**（Phase 1 用 Onboarding Skill，Phase 2 封装进 API） | 首次探路确认固化为 `boxd-project.toml`，后续预热与克隆零 LLM 成本 | [05 适配与编译缓存](./05-onboarding-and-rust-build-cache.md) |
| **D4** | **安全与交付** | **L0 → L1 → L2 硬隔离** + 双栈封内网 + Nexus 单向 ACL；Phase 1 单仓 PAT 放 `tmpfs`，Phase 2 升级宿主机凭证代理 | Phase 1 极速上线依赖 GitHub Branch Protection 兜底；Phase 2 对齐 2026 SOTA | [02 隔离与安全](./02-infrastructure-and-security.md) |
| **D5** | **资源调度** | **两级休眠降级 + LRU 5 分钟防抖冷却 + 并发编译 FIFO 信号量** | 防 200G 专盘被内存快照撑爆，防 32G 主机出现 NVMe 乒乓换出抖动 | [03 运行时与存储](./03-runtime-storage-and-scheduling.md) |
| **D6** | **观测与介入** | **CLI / 无状态 MCP 为主 + `boxd` 内置极简实时状态页（SSE `/ui`）** | 经 Nexus 在手机或浏览器一眼查看水位、缓存命中率、实时日志并一键休眠/回滚 | [04 控制面与 MCP](./04-control-plane-api-and-mcp.md) |

## 3. 明确不做项（MVP Non-Goals）

- 不做多租户账号体系、额度计费与组织权限管理。
- 不做重型 VNC 图形桌面 / 浏览器 Computer Use。
- 不维护多套动态拼装的 squashfs 工具链层（统一合并为 1 个共享只读 `dev-full.ext4`）。
- 不对已挂载可写 `/data` 的运行中 VM 复用内存快照做多机克隆（仅同机 Pause/Resume 保内存）。
- 不在 Phase 1 自研内核、自研 `russh`/Mosh 协议栈、内嵌 LLM 调度循环，也不引入 Kubernetes/PostgreSQL 重型依赖。

## 4. 架构决策记录（ADR-001 ~ ADR-009）

所有关键技术选型均经过红队审查与 2026-12 GitHub 开源源码交叉验证（详见 [06-roadmap-and-validation-handoff.md](./06-roadmap-and-validation-handoff.md)）：

### ADR-001：坚持 L0 → L1 → L2 三层嵌套 KVM，而非裸机部署
- **决策**：L0（Ubuntu 22.04）仅运行 `libvirt/qemu-kvm` 与双栈 `nftables`，所有 `nexus`/`boxd`/存储池/Firecracker 全部装入 L1（Ubuntu 24.04）隔离堡垒 VM。
- **依据**：保护个人物理主机零污染与不可横向扫描内网；`e2b-dev/runtime`（`self-host.md` 默认 `m8i.xlarge` 嵌套虚拟化）与 `aws-samples` 证实嵌套 KVM 可运行（CPU 损耗约 3%–10%+）。
- **风险与约束**：Firecracker 官方文档（`docs/prod-host-setup.md:228-237`）将嵌套 KVM 标为 *"not well tested"*，须通过 P0 任务 2 在目标主机上实测验证稳定性。

### ADR-002：VMM 选用 Firecracker `>= v1.19.0`，不切换至 `libkrun`
- **决策**：锁定 Firecracker `>= v1.19.0` + 官方预编译内核。
- **依据**：`superradcompany/microsandbox`、`smolvm`、`boxlite` 选 `libkrun` 是为兼容 macOS/Windows 进程内嵌入；`boxd` 锁定 Linux L1 堡垒机，采用 Firecracker 与 `perplexityai/SPACE`、`trailofbits/coop` 一致，拥有最小攻击面与成熟 Jailer/seccomp 生态。

### ADR-003：克隆/Fork 严格采用 `fsfreeze` + 纯磁盘 CoW 冷启动，禁止多机复用内存快照
- **决策**：从预热快照克隆与 Native Fork 均走 `fsfreeze` → CoW 磁盘克隆 → 冷启动新 Firecracker VM（`< 1.2s`）；`uffd` 内存快照仅限 Phase 2 同机 Pause/Resume。
- **依据**：Firecracker 官方文档（`docs/snapshotting/random-for-clones.md`）明确指出 `VMGenID` 无法重新播种用户态 CSPRNG，且 `virtio-mem`/`uffd` 直至 `v1.19.0` 仍在修复边界 Bug；`e2b-dev/runtime` 同样内置了 `FilesystemSnapshot` 与 `fsfreeze_pause_test.go`。

### ADR-004：抽象 `CoWBackend` Trait，在 L1 并行压测 ZFS zvol 与 btrfs reflink
- **决策**：代码层解耦存储后端，默认实现支持 `ZfsZvolBackend`（禁止 `sparse` 差分）与 `BtrfsReflinkBackend`，由 P0 任务 4 在目标宿主机的真实内存约束下实测拍板。
- **依据**：`aws-samples` 警告 ZFS hole 粒度等于 `recordsize` 会导致 `sparse` 差分静默损坏镜像；`perplexityai/SPACE` 以 `btrfs reflink` 实现 60ms 级创建且无 ZFS ARC 内存争抢，对 32 GiB 物理机极具吸引力。

### ADR-005：统一单一只读 `dev-full.ext4`，放弃多 squashfs 动态拼装
- **决策**：所有 VM 共享 1 个约 10–12 GB 的只读 `dev-full.ext4`，内置全部通用工具链。
- **依据**：个人单机场景无需为极少数冷门语言维护复杂的分层拼装状态机；只读共享下 100 台沙箱仍只占 1 份物理磁盘与宿主机页缓存。

### ADR-006：MinIO `sccache >= 0.21.0` 读写分离防投毒 + 固定路径 `/data/workspace`
- **决策**：仅受信任 Warmup VM 拥有 MinIO RW 权限；普通 L2 沙箱仅授 RO 权限（含必选 `s3:ListBucket`）并显式配置 `SCCACHE_S3_RW_MODE=READ_ONLY`、`SCCACHE_ALLOW_INCREMENTAL=cache` 与固定路径 `/data/workspace`。
- **依据**：`mozilla/sccache` `docs/S3.md` 与 Issue #2070/#2773 证实缺 `s3:ListBucket` 或未设 `READ_ONLY` 会导致 `403` 误判与 `.sccache_check` 限流；通用 Cargo 仓库无需迁移 Bazel/Buck2，CoW 预热 `target/` + `sccache v0.21.0` 仍是 2026 最优解。

### ADR-007：Guest 通信采用 `AF_VSOCK`，大文件与产物走块设备/HTTP
- **决策**：控制面 `exec`/`fsfreeze`/密钥注入走 `AF_VSOCK`（参考 `e2b-dev/runtime` `envd_vsock.go` 拨号抽象）；大文件同步（`>= 64 MiB`）走 4 路并行 HTTP PUT 或块设备。
- **依据**：`vsock` 消除对 Guest 网络栈依赖；Firecracker Discussion #5781 提示旧内核 `tokio-vsock` 存在吞吐受限，分流大流量可彻底避坑。

### ADR-008：凭证隔离分两阶段演进（Phase 1 `tmpfs` PAT → Phase 2 宿主机凭证代理）
- **决策**：Phase 1 通过 `vsock` 将单仓库 Fine-Grained PAT 注入 L2 `tmpfs /run/secrets`（永不落盘、不进快照）；Phase 2 在 L1 实现 `trailofbits/coop` `coop-proxy` 风格的轻量宿主机凭证代理，使真实 PAT 永不进入 Guest 内存。
- **依据**：2026 全部头部开源沙盒（SPACE/microsandbox/smolvm/OpenSandbox/coop/matchlock）均已转向宿主机凭证注入，分阶段实施兼顾 1–2 周上线速度与终态 SOTA 安全性。

### ADR-009：单体分层 Rust Workspace（零 K8s / 零 PostgreSQL）
- **决策**：`boxd` 采用单体 Rust（`axum` + `tokio` + `sqlx` SQLite + `rust-embed`），参考 `perplexityai/SPACE` 的 `ARCHITECTURE.toml` 思路划分 `foundation` → `domain` → `api` 内部 crate 边界。
- **依据**：避免单机维护 PG/K8s/多微服务的运维地狱，同时保持未来向多节点或开源演进的清晰边界。
