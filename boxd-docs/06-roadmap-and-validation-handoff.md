# 06. 实施路线图、GitHub 开源证据矩阵与 Coding Agent 验证交接单

> 导航：[总览](./README.md) | [01 PRD & ADR](./01-prd-and-decisions.md) | [02 隔离与安全](./02-infrastructure-and-security.md) | [03 运行时与存储](./03-runtime-storage-and-scheduling.md) | [04 控制面与 MCP](./04-control-plane-api-and-mcp.md) | [05 适配与编译缓存](./05-onboarding-and-rust-build-cache.md) | **06 路线图与验证**

## 1. GitHub 2026 开源对标与证据矩阵（截至于 2026-12-19）

本架构的每一项关键取舍（[ADR-001 ~ ADR-009](./01-prd-and-decisions.md)）均基于以下核心开源项目的源码与测试核查（严格区分 `Documented` / `Implemented` / `Test-verified`，当前尚无本地 `Runtime-verified` 实测）：

| 对标仓库（Release / Commit） | 语言 / VMM | 加权评分 | 已核验核心机制与源码证据 | 对 `boxd` 的直接决策输入 |
| :--- | :--- | :---: | :--- | :--- |
| [perplexityai/SPACE](https://github.com/perplexityai/SPACE) (`9de8fe6`) | Rust / Firecracker | **8.93** | btrfs 确定性 UUID CoW（`crates/l10_foundation/btrfs/src/lib.rs`，`Implemented`）；70+ 防火墙故障测试（`space_smoke/`，`Test-verified`）；`ARCHITECTURE.toml` | 验证 Rust + Firecracker 路线；引入 `btrfs reflink` 进入 P0 压测；吸取其 11/54 DNS 欺骗红队教训 |
| [e2b-dev/runtime](https://github.com/e2b-dev/runtime) (`2026.30` / `a925eb2`) | Go / Firecracker | **8.63** | `FilesystemSnapshot` 与 `fsfreeze`（`snapshot.go`、`fsfreeze_pause_test.go`，`Test-verified`）；`envd` over `vsock`（`envd_vsock.go`，`Test-verified`） | 验证 `fsfreeze` 纯磁盘克隆与 `vsock` 拨号抽象；规避延迟内存导出竞态 |
| [trailofbits/coop](https://github.com/trailofbits/coop) (`v0.10.0` / `5c52f7c3`) | Rust / Firecracker | **8.38** | Firecracker + Jailer（`src/firecracker_runtime.rs`，`Implemented`）；独立 `coop-proxy` + `ssh -R` 能力令牌（`src/proxy.rs`） | 最贴近 `boxd` 的单机 Rust + Firecracker 范本；作为 Phase 2 轻量宿主机凭证代理原型 |
| [superradcompany/microsandbox](https://github.com/superradcompany/microsandbox) (`v0.8.7` / `0d33a45a`) | Rust / `msb_krun` (`libkrun`) | **8.33** | 305 KB 宿主机 TLS MITM 凭证替换（`crates/network/lib/engine/secrets/handler.rs`，`Test-verified`）；`dualfs` 分层盘 | 明确排除 `libkrun` 与重型全功能透明 TLS MITM（单机过度设计） |
| [opensandbox-group/OpenSandbox](https://github.com/opensandbox-group/OpenSandbox) (`release-1.3.1` / `df8996a`) | Go / Multi + Firecracker | **8.20** | 单节点共享 Fastlet Egress + 封锁 DoT 853 + L7 金库（`components/egress/internal/fastsandbox/`，`Test-verified`） | 吸收其 DoT 853 阻断与单节点共享出口代理思想 |
| [firecracker-microvm/firecracker](https://github.com/firecracker-microvm/firecracker) (`v1.19.0`) | Rust / KVM & Nitro | 基座 | `docs/prod-host-setup.md:228-237`、`docs/snapshotting/random-for-clones.md`、Discussion #5781 | 锁定 `>= v1.19.0`；实证放弃多机内存快照克隆；规避旧内核 `vsock` 大流量传输 |
| [mozilla/sccache](https://github.com/mozilla/sccache) (`v0.21.0`) | Rust / 编译缓存 | 基座 | `docs/S3.md`、`docs/Rust.md`、Issues #2070 / #2652 / #2765 / #2773 | 锁定 `>= v0.21.0`；补全 `s3:ListBucket` + `SCCACHE_S3_RW_MODE=READ_ONLY` |

> 其他参考仓库：`aws-samples/sample-aws-self-hosted-sandbox`（`README.md:574-576` ZFS `sparse` 差分损坏警示）、`vivek1504/agent-sandbox`（netns ~55ms 延迟占比）、`liquidmetal-dev/flintlock`（`0204-root-volume-options.md` CoW 选型 RFC）、`smol-machines/smolvm`、`boxlite-ai/boxlite`、`jingkaihe/matchlock`。

## 2. 分阶段实施路线图（P0 → Phase 1 → Phase 2 → Phase 3）

| 阶段 | 周期 | 核心交付物 | 验收基准 |
| :--- | :--- | :--- | :--- |
| **P0：可行性 Spike** | 1–2 天 | 由 Coding Agent 执行第 3 节的 4 项实测任务，将关键假设推进至 `Runtime-verified` | 嵌套 KVM 20/20 次冷启动通过；`sccache` RO 命中率 > 75% 且零 `403` 报错；ZFS vs btrfs 实测拍板 |
| **Phase 1：可用 MVP** | 1–2 周 | L0→L1 双栈隔离启动脚本 + Nexus 单向 ACL + 单一 `dev-full.ext4` 构建脚本 + Firecracker `v1.19+` + 单体 Rust `boxd`（`CoWBackend` 克隆/分叉/回滚 + `tmpfs` PAT）+ `boxd-guest` (`vsock`) + MinIO `sccache v0.21+` RO/RW + 标准 SSH Proxy + Onboarding Skill | L1 双栈无法探测 L0 局域网与 DoT 853；经 Nexus 克隆 L2 并跑通首条 `exec` `< 1.5s`；`nexus-next` 单 crate 增量 `check` `< 5s` |
| **Phase 2：休眠自治 + SOTA 凭证代理** | 1–2 周 | 同机 `uffd` 热休眠恢复 + 热→冷两级降级 + LRU 5 分钟防抖 + 并发编译 FIFO 队列 + 预创建 `netns` 池 + **`coop-proxy` 风格宿主机轻量凭证代理**（PAT 彻底移出 Guest 内存） | 同机休眠唤醒 `< 500ms`；3 个 Agent 在 32G 机并发零 NVMe 抖动；Guest 内零明文 PAT 可窃取 |
| **Phase 3：MCP + SSE 控制台** | 1 周 | 无状态 Streamable HTTP `/mcp` + `rust-embed` 嵌入式单页 `/ui`（SSE 实时水位、缓存命中率、一键休眠/回滚、日志抽屉与配方确认）+ 4 路并行 HTTP 文件上传 | 3–4 个 Agent 经 Nexus 并发开发同一仓库零锁冲突、零缓存投毒，手机端可实时围观并一键回滚 |

## 3. Coding Agent P0 验证交接单（可直接执行）

以下 4 项任务可直接交给具备本地终端与 L0/L1 权限的 Coding Agent 执行，完成后回填实测数据即可启动 Phase 1 编码：

### 任务 1：核心参考仓库源码精读与模式提取
- **Clone 指定 Commit**：
  1. `https://github.com/trailofbits/coop` @ `5c52f7c3` — 精读 `src/firecracker_runtime.rs`、`src/firecracker_jail.rs`、`src/vsock_proxy.rs`、`src/proxy.rs`。
  2. `https://github.com/e2b-dev/runtime` @ `a925eb2` — 精读 `packages/orchestrator/pkg/sandbox/envd_vsock.go`、`snapshot.go`（`FilesystemSnapshot` 部分）、`fsfreeze_pause_test.go`。
  3. `https://github.com/perplexityai/SPACE` @ `9de8fe6` — 精读 `crates/l10_foundation/btrfs/src/lib.rs`、`ARCHITECTURE.toml`、`crates/l40_api/substrate/direct/src/lib.rs`。
- **产出**：提炼出可直接落入 `crates/boxd-foundation/` 的 Firecracker 启动参数模板、vsock 拨号器 trait 与 `fsfreeze` 超时恢复逻辑。

### 任务 2：L0→L1→L2 Nested KVM + Firecracker `v1.19.0` 稳定性压测
- **执行步骤**：在 Ubuntu 22.04 L0 上按 [02-infrastructure-and-security.md](./02-infrastructure-and-security.md) 拉起 Ubuntu 24.04 L1（`host-passthrough` + 双栈 `nftables`），安装 Firecracker `v1.19.0`，连续冷启动并销毁 20 次带 `virtio-vsock` 与只读 `dev-full.ext4` 的 L2 MicroVM。
- **Pass Criteria**：20/20 次启动成功无 `KVM_EXIT_FAIL_ENTRY` 或 panic；冷启动至 `boxd-guest` vsock 就绪 P95 `< 1.5s`；CPU 相比 L0 裸金属编译损耗 `< 15%`；L1 对 L0 局域网 IPv4/IPv6 与 853 端口探测 100% 丢包。
- **Fail Criteria**：出现随机 MSR/时钟挂死、冷启动 P95 `> 3s`，或出现 fd/netns 泄漏。

### 任务 3：`sccache v0.21.0` 只读防投毒与 `nexus-next` 命中率实测
- **执行步骤**：在 L1 启动 MinIO，按 [02-infrastructure-and-security.md](./02-infrastructure-and-security.md) 配置 RW 账号与 RO 账号（含 `s3:ListBucket` + `s3:GetObject`）；Warmup VM 编译 `medivhc/nexus-next` 写入缓存；独立 L2 沙箱按 [05-onboarding-and-rust-build-cache.md](./05-onboarding-and-rust-build-cache.md) 配置 `SCCACHE_S3_RW_MODE=READ_ONLY` + `/data/workspace` + `SCCACHE_ALLOW_INCREMENTAL=cache` 执行一次冷编译与一次单文件增量编译（并抽测 `tools/build-android.sh` 的 Android NDK `clang` 命中情况）。
- **Pass Criteria**：RO 沙箱 `sccache --show-stats` 显示远端命中率 `> 75%`（排除 `bin`/`proc-macro`），`Cache errors = 0`，且手动用 RO 凭据 `mc cp` 写入 MinIO 返回 `AccessDenied`。
- **Fail Criteria**：出现 `403` 中断编译、命中率 `< 40%`，或 RO 凭据可修改桶内对象。

### 任务 4：ZFS zvol vs btrfs reflink 并发编译 I/O 与内存实测拍板
- **执行步骤**：在 L1 分别准备 200G ZFS pool（`ashift=12, volblocksize=4K, compression=lz4, sync=disabled`）与 200G btrfs 分区，各自 CoW 克隆 4 份含预热 `target/` 的工作区磁盘，并发启动 4 台 L2 MicroVM 执行 `cargo check --workspace`。
- **Pass Criteria**：记录克隆耗时、4 并发编译总耗时及 L1 剩余可用内存；若 ZFS ARC 在 32 GiB 宿主机下挤占内存导致 L2 OOM 或总耗时劣于 btrfs `> 20%`，则锁定 `BtrfsReflinkBackend` 为 `boxd` 默认存储后端，否则保留 `ZfsZvolBackend`。
