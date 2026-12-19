# `boxd` 文档与代码同步状态矩阵

> 每次修改代码、脚本或实测结论时同步更新本表。初始设计基线见 [../boxd-docs/README.md](../boxd-docs/README.md)。

| 设计项 / 决策 | 设计文档来源 | 当前代码 / 脚本位置 | 实测 / 完成状态 | 相对 v1.2 文档的实测偏差说明 |
| :--- | :--- | :--- | :--- | :--- |
| **L0 双栈防火墙 + 代理** | `02-infrastructure-and-security.md` | [l0-setup-nftables.sh](../scripts/l0-setup-nftables.sh) + `/etc/nftables.conf` | **`Runtime-verified`** | 补充封锁局域网 `172.168.0.0/16`；新增 `input` 链封锁 L1 探测 L0 自身端口；放行单点代理 `10.144.144.3:7897`；已持久化至 `/etc/nftables.conf` 并启用 `nftables` |
| **L1 隔离堡垒 VM** | `02-infrastructure-and-security.md` | [l0-provision-l1.sh](../scripts/l0-provision-l1.sh) | **`Runtime-verified`** | 适配 15 GiB L0 缩配至 `8 vCPU / 6144 MiB / 30G sys + 120G sparse raw`；Ubuntu 20.04 libvirt 6.0 使用 `io=native` 替代 `io_uring`；APT 使用清华源 |
| **Firecracker 版本红线与嵌套 KVM** | `README.md` / `03` / `06` | `MIN_FIRECRACKER_VERSION`（[firecracker.rs](../crates/boxd-foundation/src/firecracker.rs)）+ [p0-task2-fc-smoke.sh](../scripts/p0-task2-fc-smoke.sh) | **`Runtime-verified`（20/20 通过）** | L1 已装 **`Firecracker v1.19.0`** + `vmlinux-6.1.155` + `64M busybox-static` ext4；严格等待 `/sbin/init` 就绪与 `vsock.sock`：20/20 通过，**p50=975ms / p95=1029ms / avg=981.4ms**（`< 1.5s` 验收线） |
| **sccache 版本红线** | `README.md` / `05` | `MIN_SCCACHE_VERSION`（[firecracker.rs](../crates/boxd-foundation/src/firecracker.rs)）+ [l1-bootstrap.sh](../scripts/l1-bootstrap.sh) | **`Runtime-verified`**（已安装） | L1 已装 **`sccache 0.21.0`** |
| **S3 编译缓存（`rustfs 1.1.0` 替代 MinIO）** | `02` / `05` | [l1-bootstrap.sh](../scripts/l1-bootstrap.sh) + [p0-task3-rustfs-iam-test.py](../scripts/p0-task3-rustfs-iam-test.py) | **`Runtime-verified`（防投毒+100% 命中）** | `rustfs 1.1.0`（`docker.1ms.run` 50s 拉取）兼容 `/minio/admin/v3/` 与只读桶策略（`s3:ListBucket` + `s3:GetObject`）；匿名/RO `GET` 缺失对象 404、`PUT` 阻断 403；`sccache 0.21.0` `NO_CREDENTIALS` + `READ_ONLY` **100% 命中、0 错误**。待补验 `nexus-next` 全仓命中率 |
| **Nexus daemon** | `02` | [l1-bootstrap.sh](../scripts/l1-bootstrap.sh) | **`Runtime-verified`**（已安装，待 join token） | L1 已直连安装 **`nexus 0.6.11`**，等待写入 join token 后入网并配置单向 ACL |
| **CoW 存储后端（btrfs vs ZFS）** | `03` / ADR-004 | [storage.rs](../crates/boxd-foundation/src/storage.rs) + [p0-task4-cow-bench.sh](../scripts/p0-task4-cow-bench.sh) | **`Runtime-verified`** | 120G `vdb` 已格式化挂载为 `/var/lib/boxd/storage`（`btrfs`, `noatime,compress=zstd:1`）；`boxd-server` 实测真实建卷/快照 **`16 ms`**/Fork 2x **`26 ms`**/回滚/带确认销毁全通过 |
| **开源精读（P0 任务 1）** | `06` | [p0-task1-reference-notes.md](./p0-task1-reference-notes.md) | **`Completed`** | 已提炼 `coop` / `e2b` / `SPACE` 模式并落地至 `vsock.rs`、`guest_client.rs`、`storage.rs` |
| **Guest `AF_VSOCK` & `fsfreeze`** | `03` | [guest_client.rs](../crates/boxd-foundation/src/guest_client.rs) + [boxd-guest](../crates/boxd-guest/src/main.rs) | **`Implemented` + `Deployed`** | release 二进制（3.4 MB）已部署至 L1 `/usr/local/bin/boxd-guest`；待 `vmlinux-6.1.155` 就绪后跑端到端实测 |
| **控制面 REST / 幂等 / MCP / SSE / UI** | `04` | [boxd-api](../crates/boxd-api/src/lib.rs) + [boxd-store](../crates/boxd-store/src/lib.rs) + [boxd-server](../crates/boxd-server/src/main.rs) | **`Runtime-verified`**（release 已部署 L1） | 9/9 测试通过；release 二进制（8.3 MB）已部署至 L1 `/usr/local/bin/boxd-server`，并完成真实 `btrfs` 生命周期冒烟验证 |
| **仓库配方 & Onboarding Skill** | `05` | [nexus-next.toml](../.boxd/nexus-next.toml) + [SKILL.md](../skills/boxd-onboarding/SKILL.md) | **`Implemented` + `Unit-tested`** | `default_mem_mib` 缩配至 `2048`（32G+ 主机可调回 `8192`） |
| **国内镜像清单** | 用户补充需求 | [china-mirrors.md](./china-mirrors.md) | **`Runtime-verified`** | 持续更新可用/淘汰源与直连 vs 代理规则 |
| **L1 systemd 服务模板** | `02` | [boxd-server.service](../deploy/boxd-server.service) + [rustfs.service](../deploy/rustfs.service) | **`Implemented`** | `boxd-server` 仅绑 `127.0.0.1:7420`，`rustfs` 仅绑 L2 网桥 `172.16.0.1:9000` |
