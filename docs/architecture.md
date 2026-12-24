# `boxd` 项目架构与安全设计文档

> 本文档描述**已实际部署并验证**的 `boxd` 架构（`HEAD: 0e497cc`）。初始设计基线见 [../boxd-docs/README.md](../boxd-docs/README.md)，所有偏差与实测结论汇总于 [sync-changelog.md](./sync-changelog.md)。

## 1. 总体拓扑（L0 → L1 → L2 三层硬件隔离）

```mermaid
flowchart TB
    subgraph Remote["远端调用方（Nexus 私有 P2P 网格）"]
        Agent["AI Coding Agent / CLI / Browser"]
        Anchor["anchor 管理节点"]
    end

    subgraph L0["L0 物理宿主机 NU-SH-1217 (Ubuntu 20.04.6, 16 vCPU, 15 GiB RAM)"]
        NFT["nftables: boxd_l0_guard\n(input 仅放 DHCP/DNS; forward 封 RFC1918/172.168/IMDS/DoT853)"]
        Proxy["单点代理 10.144.144.3:7897"]

        subgraph L1["L1 隔离堡垒机 boxd-l1 (Ubuntu 24.04, 8 vCPU, 6 GiB RAM, 30G+120G btrfs)"]
            Nexus["nexus 0.6.11 (user service)\nboxd-api / boxd-ssh"]
            Server["boxd-server (127.0.0.1:7420)\nREST / MCP / SSE / UI"]
            CredProxy["boxd-cred-proxy (172.16.0.1:7421)\n域名+路径白名单 / stdin 注入"]
            SshRelay["boxd-ssh relay (127.0.0.1:2222)\n动态转发至最新活跃 L2:22"]
            RustFS["rustfs 1.1.0 (172.16.0.1:9000)\nboxd-sccache 桶 (RO 匿名读/防投毒)"]
            CacheProxy["boxd-sccache-proxy (172.16.0.1:9002)\n可写分支命名空间 / RO 保护 / LRU 淘汰"]
            SQLite["SQLite (boxd.db)\nVM/快照/操作幂等/租约/日志/缓存/配额"]
            Btrfs["btrfs (/var/lib/boxd/storage)\nreflink CoW + mem-snapshots (0700)"]
            L2Net["br-boxd-l2 (172.16.0.1/24) + bxpool0..3\nboxd_l1_l2_guard + NAT masquerade"]

            subgraph L2A["L2 Firecracker MicroVM A (172.16.0.2)"]
                GA["boxd-guest (AF_VSOCK :5000)\nsshd :22 / ro rootfs / 4G sparse /data"]
            end
            subgraph L2B["L2 Firecracker MicroVM B (172.16.0.3)"]
                GB["boxd-guest (AF_VSOCK :5000)\n独立 tmpfs /run/secrets"]
            end
        end
    end

    Agent -->|Nexus| Nexus
    Anchor -->|Nexus ACL| Nexus
    Nexus --> Server
    Nexus --> SshRelay
    Server --> SQLite
    Server --> Btrfs
    Server -->|AF_VSOCK :5000| GA
    Server -->|AF_VSOCK :5000| GB
    SshRelay -->|TCP :22| GA
    GA -->|RO GET| RustFS
    GB -->|RO GET| RustFS
    GA -->|RW 分支前缀 / RO 回退| CacheProxy
    CacheProxy -->|SigV4 上游读写| RustFS
    GA -->|POST /forward| CredProxy
    L2Net --- GA
    L2Net --- GB
    L1 --> NFT
    NFT --> Proxy
```

### 硬件与版本基线（实机 `NU-SH-1217`）

| 层级 | 组件 / 版本 | 规格与说明 |
| :--- | :--- | :--- |
| **L0** | Ubuntu 20.04.6 LTS (`5.15.0`) | 16 vCPU / 15 GiB RAM / 321G 可用 NVMe；`libvirt 6.0` 使用 `io=native`（不兼容 `io_uring`） |
| **L1** | `boxd-l1` Ubuntu 24.04.6 (`6.8.0-155`) | 缩配 `8 vCPU` / `6144 MiB RAM` / `30G qcow2` 系统盘 + `120G` 稀疏 `raw` 数据盘（`btrfs`, `noatime,compress=zstd:1`） |
| **L2** | Firecracker **`v1.19.0`** + `vmlinux-6.1.155` | 满足 `>= v1.19.0` 红线；内核内置 `CONFIG_IP_PNP` 零 DHCP 配 IP |
| **Rootfs** | `dev-full-v1.ext4`（默认只读）<br>`android-build-v1.ext4`（可选） | `dev-full-v1.ext4`：Ubuntu 24.04 + Rust/wasm32/clang/mold/sccache/sshd/Node22/Playwright；`android-build-v1.ext4`：增量预装 JDK 17 + Android SDK/NDK r27 + `cargo-ndk`（存 `/var/lib/boxd/storage/images/` 并软链至 `/var/lib/boxd/images/`） |
| **S3 缓存** | `rustfs 1.1.0` | 替代已下线 410 的旧 MinIO 下载源；兼容 `/minio/admin/v3/` 与只读桶策略 |
| **网格接入** | `nexus 0.6.11` | 节点 `boxd-l1`（ID `a7c0c745`），`--transit-udp off`，`systemd-user` 常驻 |

## 2. Rust Workspace 分层架构（7 个 Crate）

按严格自底向上的依赖层级拆分，避免控制面与基础设施耦合：

| 层级 | Crate | 核心职责与关键模块 |
| :--- | :--- | :--- |
| **L10 基础层** | `crates/boxd-foundation` | `firecracker.rs`（配置、镜像名防穿越校验与版本红线）、`fc_api.rs`（Firecracker `--api-sock` `micro_http` 客户端）、`vsock.rs`（`AF_VSOCK` 握手）、`guest_client.rs`（Guest HTTP/JSON 客户端）、`runtime.rs`（`FirecrackerManager`、多 rootfs 解析与镜像列表、4-TAP 池、`zstd` 内存快照与恢复）、`storage.rs`（`CoWBackend` 与 `file_disk_usage`）、`net.rs`、`cred_proxy.rs`、`sccache.rs`（分支前缀规范化、防投毒保护策略、纯 Rust HMAC-SHA256 与 AWS SigV4 签验） |
| **L20 领域层** | `crates/boxd-domain` | `project.rs`（`.boxd/*.toml` 解析含 `[runtime].image`、`CacheNamespaceRecord` / `CacheObjectRecord`）、`vm.rs`（`VmRecord` / `VmState::Archived` / `accumulated_runtime_secs` / `stopped_ttl_secs` / `ttl_protected`）、`scheduler.rs`（`SchedulerPolicy`、配额与成本聚合结构 `QuotaRecord`/`CostReport`、`BuildSemaphore`） |
| **L30 存储层** | `crates/boxd-store` | SQLite（`sqlx`）：`projects`、`vms`、`snapshots`、`operations`、`activity_leases`、`exec_logs`、`exec_tasks`、`vm_events`、`api_tokens`、`project_counters`、`repo_templates`、`cache_namespaces`、`cache_objects`、`quotas`（含原子运行秒数累计、`Archived` 状态与成本/TTL 查询） |
| **L40 接口层** | `crates/boxd-api` | `lib.rs`（Axum 路由、主/子令牌鉴权、多镜像与生命周期、配额校验、26 工具 `/mcp`、SSE、`/ui`）、`cache_routes.rs`（`/v1/cache/*`、上游 `rustfs` HTTP+SigV4 客户端与 LRU 淘汰）、`cost_ttl_routes.rs`（`/v1/costs`、`/v1/quotas`、`/v1/vms/:id/ttl`、`/v1/admin/vms/ttl-sweep`） |
| **L50 服务层** | `crates/boxd-server` | 进程入口：装配存储/运行时/TAP 池、启动 60s 空闲与安全 TTL 回收器、`boxd-cred-proxy`（`:7421`）、`boxd-sccache-proxy`（`:9002`）与用户名路由 `boxd-ssh` 网关（`:2222`） |
| **L60 客户端层** | `crates/boxd-cli` | 独立 `boxd` CLI 二进制：覆盖沙箱生命周期、多镜像、`cache`、`costs`/`quota`/`ttl`、SSH 路由与 `connect` 自愈守卫 |
| **Guest** | `crates/boxd-guest` | 运行于 L2 PID 1 子进程（或直接由 `/sbin/boxd-init` exec），监听 `AF_VSOCK :5000`（`/health`、`/exec`、`/fsfreeze`、`/secrets`）；自动检测真实 `/bin/bash` 或回退 `/bin/sh -c` |

## 3. 沙箱状态机与两级空闲回收（D5 / ADR-003）

```mermaid
stateDiagram-v2
    [*] --> Running: POST /v1/vms (btrfs reflink + TAP池 + 冷启 ~1.0s)
    Running --> Paused: suspend 或 空闲>=30m (未超4台/15GiB)\nPUT /snapshot/create + zstd -1 -T2 (~541ms)
    Running --> Stopped: suspend 或 空闲>=30m (超上限/快照失败)\n销毁进程保留 /data 盘
    Paused --> Running: resume\nPUT /snapshot/load (~212ms, 同VM专享)
    Paused --> Stopped: 暂停>=6h\n删除 mem.bin.zst 保留 /data 盘
    Stopped --> Running: resume (磁盘冷启 ~1.0s)
    Stopped --> Archived: 可选 TTL 到期或管理员 sweep\n销毁磁盘卷并保留 DB/日志（禁止恢复/执行）
    Running --> Deleted: DELETE (X-Confirm-Delete)
    Paused --> Deleted: DELETE (清理 mem.bin.zst)
    Stopped --> Deleted: DELETE (销毁卷, 保留日志)
    Archived --> Deleted: DELETE (清理元数据)
```

**关键不变式**：
- **ADR-003 内存快照严禁跨 VM 克隆**（参见 [#11 热 Fork 评估报告](./hot-fork-evaluation.md)）：`mem.bin.zst`、`vmstate`、`meta.json` 存放于 `0700` 目录 `/var/lib/boxd/storage/mem-snapshots/<vm_id>/`，仅限同一 VM 原地热恢复；恢复后立即 unlink，防止磁盘膨胀。`snapshot_and_stop` 会直接销毁该 VM 的 `tap`，确保其 `host_dev_name` 在恢复前不会被其他活跃 VM 复用。
- **Fork 走纯磁盘 CoW 冷启动**：执行 `sync` + `FIFREEZE` → `btrfs reflink`（`cp --reflink=always`）→ `FITHAW` → 按源 VM `image` 启动新 MicroVM，天然隔离内存与 `/run/secrets`。
- **5 分钟防抖冷却 + 租约保活 + 安全 TTL**：`remaining_cooldown_secs` 未归零或存在有效 `activity_leases` 时，后台 60s 回收器不会驱逐该 VM；`BOXD_STOPPED_TTL_MODE` 默认为 `off`，存量 `stopped_ttl_secs=NULL` 永不被自动归档或删除。
- **L1 内存与多镜像边界**：现网 `7.8 GiB` L1（`BOXD_MAX_RUNNING_MEM_MIB=6144`）下 `android-build-v1.ext4` 建议单台 `3072–4096 MiB` 并发；将 L1 扩容至 `10–12 GiB`（`BOXD_MAX_RUNNING_MEM_MIB=8192–10240`）可稳定并行 2 台 `4096 MiB` Android/Rust 构建机。

## 4. 存储后端选型（ADR-004）

P0 任务 4 在 `boxd-l1` 实测（连续创建 4 份 CoW 克隆）：

| 后端 | 4 份总耗时 | L1 内存增幅 | 结论 |
| :--- | :---: | :---: | :--- |
| **`btrfs reflink`** | `273 ms` | **`+43 MiB`** | **当前 6 GiB L1 默认后端**（零 ARC 内存争抢） |
| `ZFS zvol` (`4K, lz4`) | `123 ms` | `+378 MiB`（~9×） | 代码已抽象保留（`ZfsZvolBackend`），适用于 32 GiB+ 宿主 |

默认 `/data` 盘为 `4 GiB` 稀疏 ext4（`BOXD_VOLUME_SIZE_GIB` 可调），未写入前几乎不占物理空间。

## 5. 纵深安全模型

### 5.1 双层防火墙矩阵

| 链路 | 规则 | 实测结果 |
| :--- | :--- | :--- |
| **L2 → `rustfs:9000`** | 允许（仅读桶策略 `s3:ListBucket` + `s3:GetObject`） | `GET` `200`/`404`，恶意 `PUT` **`403`** |
| **L2 → `boxd-sccache-proxy:9002`** | 允许（分支 SigV4 鉴权 + 前缀隔离 + RO 回退 + LRU） | 仅授权分支前缀可 `PUT`；写受保护/跨分支前缀返回 **`403 AccessDenied`** |
| **L2 → `cred-proxy:7421`** | 允许（仅 HTTPS + 能力令牌 + 域名/路径白名单） | 非白名单 **`403`**，非 HTTPS **`400`**，无效/已吊销 **`401`** |
| **L2 → 公网（NAT egress）** | 允许经 AliDNS 出网（清华源/中科大 crates） | 清华源 **`200` (0.127s)**、中科大 **`HTTP/2 200`** |
| **L2 → `boxd:7420` / `L1:22`** | 阻断 | **BLOCKED** |
| **L2 ↔ L2 横向流量** | 阻断 | **BLOCKED** |
| **L1/L2 → L0 端口 / RFC1918 / `172.168.0.0/16` / IMDS / DoT `853`** | 双层 `drop` | **全部 BLOCKED** |

### 5.2 最小权限与凭证保护

- `boxd-server.service` 以非 root 用户 `boxd` 运行，仅通过 `AmbientCapabilities=CAP_NET_ADMIN` 授予 TAP 创建/删除能力，配合 `NoNewPrivileges=true`。
- 凭据文件 `/etc/boxd/boxd.env` 与 `/etc/boxd/rustfs.env` 权限 `0600`，仅存 L1 本地。
- `boxd-cred-proxy` 通过 `curl --config -` 的 **stdin** 注入 `Authorization: Bearer` 头，真实 PAT **既不进入 L2 内存，也不出现在 L1 `/proc/<pid>/cmdline`**。
- **待用户收口项**：在 Nexus 管理节点 `anchor` 上对 `boxd-l1`（`a7c0c745`）配置单向受限 ACL（允许入站 `boxd-api`/`boxd-ssh`，禁止出站主动访问其他节点或 `exec`）。

## 6. 相对 v1.2 设计基线的实际演进

1. **MinIO → `rustfs 1.1.0`**：原 `dl.min.io/server|client/...` 返回 HTTP `410 Gone`，改为从国内镜像 `docker.1ms.run/rustfs/rustfs:latest` 提取静态 `musl` 二进制，完全兼容 S3 与只读桶策略。
2. **宿主缩配适配**：L0 15 GiB RAM 下 `boxd-l1` 缩配至 `8 vCPU / 6 GiB RAM`，`BuildSemaphore` 设为 `2`，`max_paused_vms` 设为 `4`，存储锁定 `btrfs`。
3. **Ubuntu 20.04 `libvirt 6.0` 兼容**：磁盘 IO 模式从 `io_uring` 改为 `io=native`。
4. **L0 局域网补丁**：针对实际局域网 `172.168.8.0/23`（超出 RFC1918）补充阻断 `172.168.0.0/16`，并加装 `input` 链防止探测 L0 自身服务端口。
5. **Phase 2/3 超前落地**：`--api-sock` + `zstd` 内存快照、4-TAP 预创建池、`cred-proxy` 路径前缀白名单、动态 `boxd-ssh`、流式分片上传与完整 `/ui` 均已在当前版本实机闭环。
