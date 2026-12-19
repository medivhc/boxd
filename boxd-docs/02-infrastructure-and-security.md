# 02. 三层嵌套隔离、无公网 IP Nexus 接入与纵深安全设计

> 导航：[总览](./README.md) | [01 PRD & ADR](./01-prd-and-decisions.md) | **02 隔离与安全** | [03 运行时与存储](./03-runtime-storage-and-scheduling.md) | [04 控制面与 MCP](./04-control-plane-api-and-mcp.md) | [05 适配与编译缓存](./05-onboarding-and-rust-build-cache.md) | [06 路线图与验证](./06-roadmap-and-validation-handoff.md)

## 1. 三层硬件虚拟化与私有网格拓扑

```mermaid
flowchart TB
    subgraph Remote["外部 / 本地接入端"]
        AGENT["AI Agent (MCP / CLI)"]
        HUMAN["开发者 (SSH / 手机浏览器 SSE)"]
        VPS["可选：公网 VPS Anchor (薄 TLS 反代)"]
    end

    subgraph L0["L0：Ubuntu 22.04 个人物理机 (保持干净，无公网 IP)"]
        KVM0["qemu-kvm / libvirt (nested=1, io_uring raw 专盘)"]
        FW0["L0 nftables：IPv4/IPv6 双栈封内网 + 封 DoT 853 + 封 IMDS"]
        subgraph L1["L1：Ubuntu 24.04 LTS Server 隔离堡垒 VM (host-passthrough)"]
            NEXUS["nexus daemon (单向受限 ACL：仅入站调用 boxd-*)"]
            BOXD["boxd 控制面 (127.0.0.1:7420 API/MCP/SSE + SSH Proxy)"]
            PROXY["Phase 2：轻量宿主机凭证代理 (coop-proxy 模式)"]
            SCHED["LRU 防抖调度器 + 编译队列 + 两级休眠管理"]
            MINIO["MinIO sccache (172.16.0.1:9000：Warmup RW / 沙箱 RO)"]
            COW["200G raw 盘 -> CoWBackend (ZFS zvol / btrfs reflink)"]
            subgraph L2["L2：Firecracker v1.19+ MicroVM 沙箱池"]
                VM1["MicroVM-1 (dev-full.ext4 RO + /data CoW + tmpfs secrets)"]
                VM2["MicroVM-2 (dev-full.ext4 RO + /data CoW + tmpfs secrets)"]
            end
        end
    end

    AGENT & HUMAN --> NEXUS
    VPS -. "无 Nexus 客户端时转发" .-> NEXUS
    NEXUS --> BOXD
    BOXD --> SCHED
    SCHED --> VM1 & VM2
    SCHED --> COW
    VM1 & VM2 -. "Read-Only sccache" .-> MINIO
    VM1 & VM2 -. "Phase 2 凭证注入" .-> PROXY
    VM1 & VM2 --> COW
    L1 --- FW0
    L1 --- KVM0
```

## 2. 三层安全边界与纵深加固矩阵

| 层级 | 操作系统与硬件配置 | 运行组件 | 强制安全边界（v1.2 加固） |
| :--- | :--- | :--- | :--- |
| **L0（物理主机）** | Ubuntu 22.04（零污染） | `kvm_intel/kvm_amd nested=1` + `libvirt` + L0 `nftables` | **双栈物理封死局域网**：`DROP` L1 发往 IPv4 私有段、IPv6 链路本地/ULA/组播、云元数据段与 DoT 853 端口的一切流量，仅放行公网出站 |
| **L1（隔离堡垒 VM）** | Ubuntu 24.04 LTS Server（`host-passthrough`，30G 系统盘 + 200G 预分配 `raw` 盘配 `cache=none, io=io_uring`） | `nexus` + `boxd` + `Firecracker v1.19+` + `CoW 存储` + `MinIO` | **Nexus 单向受限 ACL**：仅允许个人授权设备入站调用 `boxd-*`，**禁止 L1 主动向网格内其他个人设备发起连接或 `nexus_exec`**；所有控制面仅监听 `127.0.0.1` |
| **L2（Agent 沙箱池）** | Firecracker `>= v1.19.0`（官方内核 + 独立 netns） | `boxd-guest` (`vsock`) + 只读 `dev-full.ext4` + 可写 `/data` | **四重防护**：① L1 `nftables` 阻断 L2 间横向通信；② MinIO 仅授 RO（含 `s3:ListBucket`）防投毒；③ Phase 1 单仓 PAT 仅入 `tmpfs` 不进快照；④ Phase 2 迁至宿主机凭证代理 |

## 3. L0 与 L1 `nftables` 双栈网络隔离规则模板

吸收 `perplexityai/SPACE` 红队教训（DNS 欺骗绕过）与 `opensandbox-group/OpenSandbox` / `vivek1504/agent-sandbox` 实践，L0 在 `virbr-boxd` 转发链上强制执行以下封锁（IPv4 + IPv6 双栈）：

```nft
table inet boxd_l0_guard {
    chain forward {
        type filter hook forward priority 0; policy accept;

        # 仅针对 L1 堡垒机所在网桥接口生效
        iifname "virbr-boxd" ct state established,related accept

        # 1. 封死 IPv4 局域网与元数据段（RFC1918 + CGNAT + Link-Local/IMDS）
        iifname "virbr-boxd" ip daddr {
            10.0.0.0/8,
            172.16.0.0/12,
            192.168.0.0/16,
            100.64.0.0/10,
            169.254.0.0/16,
            127.0.0.0/8
        } drop

        # 2. 封死 IPv6 链路本地、ULA 内网与组播
        iifname "virbr-boxd" ip6 daddr {
            fe80::/10,
            fc00::/7,
            ff00::/8,
            ::1/128
        } drop

        # 3. 封锁 DNS-over-TLS (853)，防止绕过 L1 DNS 审计（参考 OpenSandbox）
        iifname "virbr-boxd" tcp dport 853 drop
        iifname "virbr-boxd" udp dport 853 drop
    }
}
```

> **L1 侧补充约束**：`boxd` 在 L1 仅监听 `127.0.0.1:7420` 与 `127.0.0.1:2222`（**绝不监听 `0.0.0.0` 或 TAP 网桥 IP**，彻底杜绝 `aws-samples` 早期 PR #31 暴露的 Guest 访问宿主机管理端口导致跨租户 RCE 的同类漏洞）；MinIO 仅在 `172.16.0.1:9000` 对 L2 暴露 S3 接口，且强制校验 IAM 凭据。

## 4. 无公网 IP Nexus 接入与单向 ACL

L1 上 `nexus` 仅以单向受限模式发布 2 个本地回环服务：
- **`boxd-api`（`127.0.0.1:7420`）**：REST API + SSE 事件流 + 无状态 `/mcp` + 嵌入式单页控制台 `/ui`（详见 [04-control-plane-api-and-mcp.md](./04-control-plane-api-and-mcp.md)）。
- **`boxd-ssh`（`127.0.0.1:2222`）**：轻量 TCP Proxy / `ProxyJump` 入口，将 SSH 流量转发至目标 L2 MicroVM 内的标准 `openssh-server`。

> **单向受限原则**：即使极端情况下 L1 被攻破，Nexus ACL 拒绝 L1 向个人手机、笔记本或家庭/办公设备发起任何主动会话，确保爆炸半径严格锁死在 L1 内部。

## 5. MinIO `sccache` 防投毒 IAM 策略（v1.2 必选补丁）

根据 `mozilla/sccache` `docs/S3.md` 与 Issue #2070 实证，MinIO 只读账号**必须同时授予 `s3:ListBucket` 与 `s3:GetObject`**（缺少 `s3:ListBucket` 会导致 S3 对缺失缓存对象返回 `403` 而非 `404`，破坏 miss 判定）。

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "SccacheReadOnlyListForMissDetection",
      "Effect": "Allow",
      "Action": ["s3:ListBucket"],
      "Resource": ["arn:aws:s3:::boxd-sccache"]
    },
    {
      "Sid": "SccacheReadOnlyGetObjects",
      "Effect": "Allow",
      "Action": ["s3:GetObject"],
      "Resource": ["arn:aws:s3:::boxd-sccache/*"]
    }
  ]
}
```

- **Warmup 专用账号**：仅在受信任的依赖预热流水线中挂载，拥有 `s3:PutObject` + `s3:DeleteObject` + `s3:GetObject` + `s3:ListBucket`。
- **普通 L2 沙箱账号**：仅使用上述只读策略，并在 Guest 内显式设置 `SCCACHE_S3_RW_MODE=READ_ONLY`（详见 [05-onboarding-and-rust-build-cache.md](./05-onboarding-and-rust-build-cache.md)）。

## 6. 凭证安全两阶段演进（Phase 1 → Phase 2）

| 阶段 | 凭证承载方式 | 安全边界与适用前提 |
| :--- | :--- | :--- |
| **Phase 1（MVP）** | 启动时经 `AF_VSOCK` 将**单仓库 Fine-Grained PAT** 注入 Guest 内存盘 `/run/secrets`（`tmpfs`, 4 MiB, `mode=0700`） | 永不落盘、永不进磁盘快照；权限锁死单仓库的 `Contents: Write`（配合 GitHub Branch Protection 禁止直推 `main`）。**残余风险**：被提示词注入的 Guest 代码在运行期间可读出该单仓 PAT |
| **Phase 2（对齐 2026 SOTA）** | 在 L1 引入 **`trailofbits/coop` `coop-proxy` 风格的轻量宿主机凭证代理**（按 VM 分配短期能力令牌，通过 `vsock` 或 `ssh -R` 暴露给 Guest） | 真实 GitHub PAT 与外部 API Key **永不进入 L2 内存**；宿主机代理仅对白名单域名（如 `github.com` / `api.github.com`）与允许的 Git 仓库路径注入真实 `Authorization` 头，零透明 TLS MITM 证书维护负担 |

## 7. L0 → L1 → L2 资源切分参考

| L0 物理机规格 | 分配给 L1 (Ubuntu 24.04) | 存储缓存预留（ZFS ARC / btrfs 页缓存） | 推荐并发活跃 L2 (4C8G) | 一级热休眠上限（`Paused`） | 二级冷休眠（`Stopped`） |
| :--- | :--- | :--- | :--- | :--- | :--- |
| 16 vCPU / 32 GiB RAM | 12 vCPU / 20 GiB RAM | ZFS ARC ≤ 3 GiB（或选 btrfs 零硬占） | 2 台（编译队列上限 2） | 5 台（约 15 GiB 盘） | 50+ 台 |
| 16–32 vCPU / 64 GiB RAM | 14–24 vCPU / 40 GiB RAM | ZFS ARC ≤ 6 GiB | 4 台（编译队列上限 3） | 8 台（约 25 GiB 盘） | 100+ 台 |
