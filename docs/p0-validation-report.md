# `boxd` P0 验证与环境实测记录

日期：2026-12-19 | 主机：`NU-SH-1217`（Ubuntu 20.04.6 LTS，16 vCPU / 15 GiB RAM / 321G 可用 NVMe）

## 1. L0 → L1 隔离与国内网络实测（`Runtime-verified`）

- **L1 规格（已缩配适配 15 GiB L0）**：`boxd-l1`（Ubuntu 24.04.6 Server，内核 `6.8.0-155-generic`），`8 vCPU` / `6144 MiB RAM` / `30G qcow2` 系统盘 + `120G` 稀疏 `raw` 数据盘（`cache=none, io=native` 兼容 Ubuntu 20.04 libvirt 6.0）。
- **嵌套虚拟化确认**：`/dev/kvm` 存在，`vmx` flag 可见（16 核），`/dev/vhost-vsock` 可用。
- **双栈防火墙 `boxd_l0_guard` 实测发现并修复 2 个穿透漏洞**：
  1. 本机所在局域网使用 **`172.168.8.0/23`**（不在 RFC1918 `172.16.0.0/12` 内），已显式补充阻断 `172.168.0.0/16`。
  2. 访问 L0 自身地址（如 `192.168.122.1`）走的是 `input` 链而非 `forward` 链，已新增 `input` 链仅放行 DHCP（UDP 67）、DNS（TCP/UDP 53）与 `established,related`，其余全 `drop`。
- **修复后实测结果**：
  - `172.168.8.1:80` / `172.168.9.202:80` / `192.168.55.1:80` / `192.168.122.1:80` / `192.168.133.1:22` / `169.254.169.254:80` / DoT `853` → **全部 BLOCKED OK**。
  - 单点代理 `10.144.144.3:7897` 访问 GitHub API → **HTTP 200 (0.387s)**。
  - 直连清华镜像站 → **HTTP 200 (0.202s)**。

## 2. P0 任务 1：开源源码模式提炼（`Completed`）

详见 [p0-task1-reference-notes.md](./p0-task1-reference-notes.md)（已核查 `trailofbits/coop`、`e2b-dev/runtime`、`perplexityai/SPACE` 指定 commit 的核心文件）。

## 3. P0 任务 4：`btrfs reflink` vs `ZFS zvol` 实测（`Runtime-verified`）

在 `boxd-l1` 内（基线：已用 `470 MiB`，可用 `5453 MiB`），基于 `8G` 稀疏环回镜像、`2G` ext4 基础盘（写入 256 MiB 随机数据）连续创建 **4 份 CoW 克隆**：

| 后端 | 4 份克隆总耗时 | 平均每份 | L1 内存变化 | 结论 |
| :--- | :---: | :---: | :---: | :--- |
| **`btrfs reflink`** | **273 ms** | ~68 ms | `+43 MiB`（可用 `5410 MiB`） | **推荐设为当前 15G L0 / 6G L1 主机默认后端**（零 ARC 内存争抢） |
| **`ZFS zvol`** (`volblocksize=4K, lz4, sync=disabled`) | **123 ms** | ~31 ms | `+378 MiB`（可用 `5074 MiB`） | 克隆略快但内存占用约为 btrfs 的 **9 倍**，且 ZFS 提示 `volblocksize=4K < 16K` 建议值 |

## 4. 真实 `boxd-server` + `btrfs` 专盘冒烟验证（`Runtime-verified`）

- 已将 `boxd-l1` 的 `120G` 稀疏 `raw` 盘 `/dev/vdb` 格式化为 `btrfs`（`LABEL=boxd-data`），挂载至 `/var/lib/boxd/storage`（`noatime,compress=zstd:1,nofail`）并写入 `/etc/fstab`。
- 编译部署 release 二进制（`boxd-server` 8.3 MB、`boxd-guest` 3.4 MB）至 L1 `/usr/local/bin/`，实测结果：
  - `POST /v1/vms`：真实创建 `1.0G` ext4 基础盘。
  - `POST /v1/vms/:id/snapshots`（`cp --reflink=always`）：**`16 ms`**。
  - `POST /v1/vms/:id/fork`（2 份子卷）：**`26 ms`**（~13 ms/份）。
  - `POST /v1/vms/:id/restore`：原地回滚成功。
  - `DELETE /v1/vms/:id`（携带 `X-Confirm-Delete`）：卷文件已清理。

## 5. `rustfs 1.1.0` + `sccache 0.21.0` S3 防投毒与缓存实测（`Runtime-verified`）

- 通过国内高速镜像 `docker.1ms.run/rustfs/rustfs:latest`（810 MB，50s 拉完）提取静态 `musl` 二进制部署至 L1 `/usr/local/bin/rustfs`（替代已返回 410 且体积过大的 MinIO AIStor 下载），L0 临时镜像已清理。
- **无 `mc` 依赖防投毒验证脚本**：[p0-task3-rustfs-iam-test.py](../scripts/p0-task3-rustfs-iam-test.py)（纯 Python 标准库 SigV4），实测结果：
  - `PUT /boxd-sccache`：HTTP 200；`GET /minio/admin/v3/info`：HTTP 200；`PUT add-canned-policy boxd-sccache-ro`：HTTP 200；`PUT bucket read-only policy`（`s3:ListBucket` + `s3:GetObject`）：HTTP 204。
  - **缺失对象检测**：匿名/只读 `GET /boxd-sccache/nonexistent-probe` → **HTTP 404**（不会误判为 403）。
  - **防投毒阻断**：匿名/只读 `PUT /boxd-sccache/poison.txt` → **HTTP 403**。
  - **RW → RO 真实编译命中**：RW 写入后重启 `sccache`，普通沙箱使用 `SCCACHE_S3_NO_CREDENTIALS=true` + `SCCACHE_S3_RW_MODE=READ_ONLY` → **`Cache hits rate = 100.00%`**，`Cache errors = 0`（连 RO Key 都无需注入 L2 沙箱！）。
- **待补验项**：`medivhc/nexus-next` 全仓 Rust/NDK 命中率实测。

## 6. P0 任务 2：Nested KVM + Firecracker `v1.19.0` 20x 冷启动实测（`Runtime-verified`）

- 测试条件：`L0`（Ubuntu 20.04.6 / `5.15.0`）→ `L1`（`boxd-l1`，Ubuntu 24.04 / `6.8.0-155`）→ `L2`（Firecracker `v1.19.0` + `vmlinux-6.1.155` + `64M` 只读 `busybox-static` ext4 + `virtio-vsock`）。
- 严格校验条件：`vsock.sock` 存在 **且** 用户态 `/sbin/init` 输出 `BOXD_SMOKE_INIT_READY`（已修正首轮提前匹配内核横幅的问题），无 `KVM_EXIT_FAIL_ENTRY` 或 panic。
- **20/20 次全部通过（0 失败）**：
  - `min = 963 ms`
  - `p50 = 975 ms`
  - `p95 = 1029 ms`（验收红线 `< 1500 ms`，**通过**）
  - `max = 1038 ms`
  - `avg = 981.4 ms`

## 7. Phase 1 端到端实测：`boxd-server` → `Firecracker v1.19.0` → `AF_VSOCK :5000` → `boxd-guest`（`Runtime-verified`）

- Guest 镜像：使用 [l1-build-guest-rootfs.sh](../scripts/l1-build-guest-rootfs.sh) 构建 `128M` 只读 `/var/lib/boxd/images/boxd-guest-rootfs.ext4`（含 `busybox-static`、`boxd-guest` 及其 6 个 glibc 运行库、`/sbin/boxd-init`）。
- 实测捕获并修复 2 个真实边界问题：
  1. Firecracker 在 Guest 尚未监听端口时会直接关闭 `CONNECT 5000` 返回 EOF；已在 [vsock.rs](../crates/boxd-foundation/src/vsock.rs) 拆分 `VsockError::Refused`（瞬态重试），不再误判为永久错误提前杀 VM。
  2. `busybox` 拒绝 `/bin/bash -> busybox` 软链（`bash: applet not found`）；已在 [boxd-guest](../crates/boxd-guest/src/main.rs) 自动检测真实 `/bin/bash`，否则回退 `/bin/sh -c`。
  3. 同时将 `boxd-guest` 的 vsock HTTP 读取改为按 `Content-Length` 完整帧读取，避免多包分片截断。
- **全链路实测结果（`BOXD_RUNTIME_MODE=firecracker BOXD_STORAGE_BACKEND=btrfs`）**：
  - `POST /v1/vms`（新建 1G ext4 `/data` + 拉起 Firecracker + `vsock /health` 就绪）：**`1053 ms`**。
  - `POST /v1/vms/:id/exec`（经 `AF_VSOCK :5000`）：`exitCode=0`，**`4 ms`**，验证内核 `6.1.155+`、`tmpfs on /run/secrets (size=4096k,mode=700)`、`/dev/vdb on /data (ext4,noatime,commit=60)`，并写入 `/data/marker.txt`。
  - `POST /v1/vms/:id/secrets`：写入 Guest `tmpfs /run/secrets/test_pat`，权限实测 **`600`**、长度 **`29B`**。
  - `POST /v1/vms/:id/fork`（**真实 `with_fsfreeze` `FIFREEZE` → `btrfs reflink` 快照 → `FITHAW` → 冷启动 VM #2**）：**`1100 ms`**。
  - **跨 VM 隔离验证**：VM #2 完整继承 `/data/marker.txt`（`hello-from-vm1`），且**不存在** VM #1 的 `/run/secrets/test_pat`（`SECRET_ISOLATED_OK`）。
  - `DELETE` 双机后 `/v1/health` 返回 `active_microvms=0`。

## 8. 真实 `medivhc/nexus-next` 配方校验

- 已通过 SSH 浅拉取 `medivhc/nexus-next` 目录树核查 [nexus-next.toml](../.boxd/nexus-next.toml)：
  - 确认存在：`Cargo.lock`、`web/package-lock.json`、`apps/nexus-management/package-lock.json`、`tools/build-clash-rs.sh`、`tools/check.py`、`tools/ci_plan.py`。
  - **发现并修正 2 项漂移**：仓库 HEAD 不存在 `rust-toolchain.toml` 与 `android/build.gradle`，已从 [nexus-next.toml](../.boxd/nexus-next.toml) 移除，避免指纹计算漂移。

## 9. 真实 `dev-full-v1.ext4`（Ubuntu 24.04 工具链盘）实测（`Runtime-verified`）

- 构建脚本：[l1-build-dev-full.sh](../scripts/l1-build-dev-full.sh)（清华源 `debootstrap noble`，**1m 52s** 完成，8G 稀疏盘实占 **1.3G**）。
- 通过 `boxd-server`（`BOXD_RUNTIME_MODE=firecracker BOXD_ROOTFS_PATH=/var/lib/boxd/images/dev-full-v1.ext4`）真实拉起 Firecracker `v1.19.0`：
  - 冷启动至 `AF_VSOCK :5000 /health` 就绪：**`1063 ms`**。
  - `/exec` 实测工具链：`Ubuntu 24.04 LTS`、`clang 18.1.3`、`mold 2.30.0`、`sccache 0.21.0`、`git 2.43.0`、`Python 3.12.3`、`SCCACHE_S3_RW_MODE=READ_ONLY`、`SCCACHE_S3_NO_CREDENTIALS=true`、`/etc/cargo/config.toml`（`ustc` sparse index）。
- **待补充项**：按需在 `dev-full-v1.ext4` 内安装 `rustup`（`rsproxy.cn`）/ `cargo-nextest` / Node 22 / Android NDK，并接入 `nexus` join token 后常驻运行。

## 10. Nexus 入网与 L1 常驻服务实测（`Runtime-verified`）

- **Nexus 入网**：`boxd-l1`（ID `a7c0c745`，`nexus 0.6.11`，`systemd-user` `active`/`enabled`，`--transit-udp off`）已通过长码批准入网：
  - `anchor`（`4259f76b`）：在线，直连 `195 ms`；`nexus exec anchor -- hostname` → `racknerd-1e8245e`。
  - `tencent-vps`（`41c3d95f`）：在线，直连 `365 ms`；`hermes-wb`（`69e202f3`）：在线，中继 `54 ms`。
  - 中继 `https://signal.bewith.link`：`当前活跃`；`gcp-tw-7de9.duckdns.org`：`可拨号`。
- **服务发布与健康检查**：
  - `nexus publish boxd-api --port 7420 --host 127.0.0.1 --proto http --env BOXD_API_URL=http://{addr}`
  - `nexus service health-check boxd-api --http-path /v1/health` → 探测 **可用**（`0 ms`）。
- **L1 systemd 常驻服务**：
  - `rustfs.service`：`active` / `enabled`，仅绑 `172.16.0.1:9000`；`boxd-sccache` 桶策略已初始化（缺失 `GET` → `404`，恶意 `PUT` → `403`）。
  - `boxd-server.service`：`active` / `enabled`，仅绑 `127.0.0.1:7420`（`BOXD_RUNTIME_MODE=firecracker`、`BOXD_STORAGE_BACKEND=btrfs`、`BOXD_ROOTFS_PATH=/var/lib/boxd/images/dev-full-v1.ext4`）。
  - `BOXD_API_TOKEN` 与 `RUSTFS_SECRET_KEY` 均在 L1 `/etc/boxd/*.env`（`0600`）本地随机生成，未打印或入库。

## 11. 常驻 `boxd-server.service` 内真实 Rust 编译与 `cred_proxy` 实测（`Runtime-verified`）

- **`rsproxy.cn` 工具链注入**：[l1-install-rust-in-devfull.sh](../scripts/l1-install-rust-in-devfull.sh) 在 **16s** 内将 `rustc 1.100.1` + `cargo 1.100.1` + `clippy` + `rustfmt` 装入 `dev-full-v1.ext4`（`/opt/rustup` + `/opt/cargo`），总实占 **`1.6 GiB`**。
- **实测捕获并修复只读 rootfs 挂载点缺陷**：`debootstrap` 未预建 `/data` 与 `/run/secrets`，导致只读 `/dev/vda` 下 `mkdir` 报错；已预建目录并将 `/tmp` 挂载为 `512M tmpfs`（`mode=1777`），同步更新 [l1-build-dev-full.sh](../scripts/l1-build-dev-full.sh)。
- **线上 `boxd-server.service` 全链路实测**：
  - `GET /ui`：HTTP **200**。
  - `POST /v1/vms`（`dev-full-v1.ext4` 冷启动 + `vsock /health`）：**`1088 ms`**。
  - **L2 内真实 Rust 编译运行**（`cargo run --offline`，`clang` + `mold 2.30.0`）：`exitCode=0`，**`521 ms`**，输出 `BOXD_RUST_IN_L2_OK`。
  - **宿主机凭证代理 API**：`POST /v1/vms/:id/capabilities` 返回 `201`（不回显真实 PAT）；`api.github.com:443` → **`200`**，`evil.example.com` → **`403`**，删 VM 后 → **`401`**。
  - **离线日志留存**：VM 删除后 `GET /v1/vms/:id/logs` 仍可读取完整历史（`1` 条）。
- **`boxd-l2-net.service`**：已安装启用，`br-boxd-l2` + `boxd_l1_l2_guard` 开机自启。

## 12. 跨设备 Nexus 可见性、per-VM `tap` 网络隔离与跨 MicroVM `sccache` 实测（`Runtime-verified`）

- **跨设备 Nexus 验证**：远端管理节点 `anchor`（`racknerd-1e8245e`）执行 `nexus ls boxd-l1` 可见已发布的 `boxd-l1/boxd-api`（`http`, `BOXD_API_URL=http://{addr}`），`boxd-l1` 健康检查探针 **`可用`（0 ms）**。
- **per-VM `tap` + `CAP_NET_ADMIN`**：[runtime.rs](../crates/boxd-foundation/src/runtime.rs) 与 [boxd-server.service](../deploy/boxd-server.service)（`AmbientCapabilities=CAP_NET_ADMIN`）为每台 L2 自动创建 `tap<suffix>` 并挂接 `br-boxd-l2`，经 `vmlinux-6.1.155` 内核 `CONFIG_IP_PNP` 零 DHCP 自动分配 `172.16.0.x/24`。
- **双 L2 实测隔离矩阵**：
  - `172.16.0.1:9000` (`rustfs /health`) → **HTTP `200`**
  - `172.16.0.1:9000/boxd-sccache/l2-poison` (`PUT`) → **HTTP `403`**（防投毒生效）
  - `172.16.0.1:7420` (`boxd-server`) → **BLOCKED**
  - `172.16.0.1:22` (L1 SSH) → **BLOCKED**
  - `172.16.0.3` → `172.16.0.2:5000` (L2 ↔ L2 横向) → **BLOCKED**
  - 两台 VM 删除后 `br-boxd-l2` 残留 TAP 数 → **`0`**
- **跨 MicroVM `sccache 0.21.0` 实测（`clang`）**：
  - **踩坑记录**：`dev-full-v1.ext4` 默认导出 `SCCACHE_S3_NO_CREDENTIALS=true`，Warmup VM 注入 RW Key 时必须先 **`unset SCCACHE_S3_NO_CREDENTIALS`**，否则 `sccache` 报错拒绝启动。
  - Warmup L2（`172.16.0.2`, RW）写入后，全新独立无凭据 RO L2（`172.16.0.3`, `NO_CREDENTIALS=true` + `READ_ONLY`）：**`Cache hits rate = 100.00%`**，**`Cache errors = 0`**。

## 13. L2 出网 NAT、双层防火墙、交互式 `/ui` 与真实项目注册（`Runtime-verified`）

- **L2 出网 NAT + AliDNS**：`dev-full-v1.ext4` 写入 `/etc/resolv.conf`（`223.5.5.5` / `119.29.29.29`），[l1-setup-l2-net.sh](../scripts/l1-setup-l2-net.sh) 增加 `forward` RFC1918/`172.168.0.0/16`/IMDS/DoT853 纵深阻断与 `postrouting` NAT `masquerade`。
- **L2 内实测**：
  - `https://mirrors.tuna.tsinghua.edu.cn/ubuntu/` → **HTTP `200`（`0.127s`）**
  - `172.168.8.1:80` / `192.168.133.1:22` / `DoT 853` / `172.16.0.1:7420` → **全部 `BLOCKED_OK`**
- **线上项目与控制台**：
  - `POST /v1/projects` 成功注册真实 [nexus-next.toml](../.boxd/nexus-next.toml)，`POST /v1/projects/medivhc-nexus-next/warmup` 返回 `202 Accepted`。
  - 升级内置 `/ui`（状态水位、新建/休眠/唤醒/回滚/日志/销毁、实时 SSE 事件流），已部署并经 `GET /ui` 实测可用。

## 14. 异步 Warmup 流水线、文件上传与全量 11/11 MCP 实测（`Runtime-verified`）

- **实测捕获并修复 Warmup 快照脏页丢失问题**：初版 `warmup_project_impl` 直接 `kill` Firecracker 后拍快照，导致新克隆 VM 读不到未刷盘的 `warmed.txt`；已在停机快照前强制执行 `sync` + `fsfreeze()`（[boxd-api](../crates/boxd-api/src/lib.rs)）。
- **线上 `boxd-server.service` 实测**：
  - `POST /v1/projects/live-warm-demo/warmup` → `GET /v1/operations/:id` 轮询至 **`succeeded`**（`snap-5711ad57bd` 之后重跑生成新快照）。
  - `POST /v1/vms` 自动克隆预热 `btrfs` 快照 → 新 VM 直接继承 **`WARMED_BY_PIPELINE_OK`**。
  - `PUT /v1/vms/:id/files`：`/etc/evil` → **HTTP `400`**（防穿越生效）；`/data/workspace/pushed.txt` → **`FILE_UPLOAD_OK`**。
  - `POST /mcp` `tools/call` `project_fast_check`：**`exitCode=0`（`3 ms`）**，输出 `WARMED_BY_PIPELINE_OK\nFILE_UPLOAD_OK`。
  - 删除后 `br-boxd-l2` 残留 TAP → **`0`**。

## 15. L0 vs L2 `rustc` 编译开销与真实 `cred-proxy` HTTPS 转发实测（`Runtime-verified`）

- **L0 裸金属 vs L2 嵌套 KVM 编译耗时对比**（纯 Rust 20 函数 `-O` 微基准，3 次测量）：
  - **L0 裸金属**（`rustc 1.99.0`）：`50ms / 47ms / 48ms`（均值 **`48 ms`**）。
  - **L2 嵌套 KVM**（`rustc 1.100.1`）：冷启动第 1 次 `556 ms`（二进制与页缓存冷载入），预热后 **`62 ms / 56 ms`**（第 3 次相对 L0 约 `+16.7%`，受限于 Ubuntu 20.04 `5.15` L0 内核与极小基准放大进程启动噪声）。
- **真实 L2 → L1 `boxd-cred-proxy`（`172.16.0.1:7421`）转发实测**（[proxy.rs](../crates/boxd-server/src/proxy.rs)）：
  - 真实 Token 经 `curl --config -` stdin 注入，**永不进入 L2 内存或 `/proc/<pid>/cmdline`**。
  - 从 L2 内发起探测：`bad_cap` → **`401`**、`evil_host` → **`403`**、`http://` → **`400`**、`https://api.github.com/zen`（注入 dummy token）→ **`401`**（GitHub 真实响应）、`172.16.0.1:7420` → **`BLOCKED`**、删 VM 后能力令牌吊销 → **`401`**、残留 TAP → **`0`**。

## 16. 全量三阶段收官实测（`Runtime-verified`）

- **Phase 1.1 & 1.2（扩展工具链 + 动态 `boxd-ssh`）**：
  - `dev-full-v1.ext4`（`2.4G` 实占）已装 `OpenSSH_9.6p1`（仅公钥）、`Node v18.19.1`（Ubuntu 24.04 apt 默认版本）、`pnpm 12.30.1`、`wasm32-unknown-unknown`；修复 chroot 脚本退出前覆盖 L1 `127.0.0.53` 为阿里 DNS `223.5.5.5`/`119.29.29.29`。
  - Nexus 已发布 **`boxd-l1/boxd-ssh`**（`127.0.0.1:2222`, `tcp`）；L0 经 `ProxyJump` 实测 `ssh -p 2222 root@127.0.0.1` 登录成功，`scp` 二进制传输实测 **`28.9–37.4 MB/s`**。
- **Phase 1.3（真实 `medivhc/nexus-next` `sccache` 跨机命中率）**：
  - 测试目标：`nexus-core-proto` + `nexus-net-core` + `nexus-term-proto` + `nexus-wire`（`CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 -j 2`，`mirrors.ustc.edu.cn` sparse 索引，`rustfs:9000/boxd-sccache/medivhc-nexus-next/`）。
  - **Warmup L2（RW `sccache`）**：**`62,098 ms`**（下载 80+ crates + 编译，写入 `87` 对象，均值写入 **`0.028 s`**，`0` 错误）。
  - **独立无凭据 RO L2（`NO_CREDENTIALS=true` + `READ_ONLY`，冷 `target/`）**：**`26,661 ms`**（**2.33× 加速**），**`Cache hits = 87 / 87`（`100.00%`）**，`83` Rust + `4` Assembler，`Cache misses = 0`，`Cache errors = 0`，均值读取 **`0.003 s`**。
- **Phase 2.1 / 2.2 / 2.3 / 2.4（`--api-sock` + `zstd` 内存快照 + TAP 池 + 路径白名单）**：
  - 修复 `fc_api.rs` 按 `Content-Length` 读取 Firecracker `micro_http` 响应；实测 `POST /pause` → `/v1/stats` (`paused: 1`) → `POST /unpause` 通过。
  - **同 VM `zstd -1 -T2` 压缩内存快照 `Paused` 与热恢复**（ADR-003，严禁跨 VM 克隆）：`512 MiB` VM 休眠耗时 **`541 ms`**（压至 **`17 MiB`**，~30×）；热恢复 **`212 ms`**（对比冷启 `1053 ms` 约 **5× 加速**），`tmpfs /tmp/ram_marker` 返回 **`MEM_SURVIVED_ZSTD_OK`**。
  - **4-TAP 预创建池**（`bxpool0..3`）：启动即 `4/4` 就绪；**默认稀疏卷**提升至 **`4 GiB`**（`BOXD_VOLUME_SIZE_GIB` 可配）。
  - **路径前缀白名单 `allowed_path_prefixes`**：L2 实测 `/repos/other/repo`→**`403`**、`/../other`→**`403`**、`/repos/medivhc/nexus-next`→**`401`**（GitHub 真实响应）。
- **Phase 3.1 / 3.2 / 3.3（分片上传 + `/ui` 升级 + 3-Agent 并发 MCP 压测）**：
  - 分片上传 `PUT /v1/vms/:id/files/chunk` + `POST /commit`（流式落盘 + SHA-256）：实测 2 片拼接 SHA-256 完全一致。
  - `/ui` 已接入 `/v1/stats`（TAP 池、内存快照、运行/暂停/停止计数）、项目配方预热面板与右侧 Exec/日志抽屉。
  - **3-Agent 并发 MCP 压测**：3 线程并发 `sandbox_acquire` + `sandbox_exec(is_build=true)`（压过 `BuildSemaphore(2)`）+ Agent 1 `sandbox_fork`（峰值 4 台 L2），总耗时 **`4,768 ms`**，3 次 `PUT` 投毒探测全部 **`403`**，销毁后 `active_microvms=0`、`build_slots=2/2`、`tap_pool=4/4`、残留 TAP `0`。
- **已知小项 / 待用户确认**：
  - **Phase 1.4（用户侧操作）**：需在管理设备 `anchor` 上对节点 `boxd-l1`（`a7c0c745`）配置单向受限 Nexus ACL（允许入站访问 `boxd-api`/`boxd-ssh`，禁止 `boxd-l1` 主动访问其他设备/`exec`）。
  - `dev-full-v1.ext4` 当前为 Ubuntu 24.04 apt 默认 `Node v18.19.1`（若业务强需 Node 22，可后续按需升级）。
  - `POST /v1/vms` 对已删除的同名 VM 当前会因 SQLite `name UNIQUE` 返回 `500`（可后续改为软删释放或返回 `409 Conflict`）。

## 17. 当前组件与代码状态

- **Firecracker CI 内核**：`firecracker-ci/v1.15/x86_64/vmlinux-6.1.155`（42.2 MB，含 `CONFIG_IP_PNP`）。
- **L1 常驻服务**：`nexus.service`（user，发布 `boxd-api` + `boxd-ssh`）、`boxd-l2-net.service`（开放 `9000` + `7421`，封死 `7420` + `22`）、`rustfs.service`、`boxd-server.service`（`7420` 回环 + `7421` `cred-proxy` + `2222` `boxd-ssh` 动态转发 + 4-TAP 池 + `zstd` 内存快照）均 `active`/`enabled`。
- **`boxd` Rust Workspace**：6 个 crate 全部编译通过，单元 + 集成测试 **12/12 PASSED**，release 二进制已部署 L1。
