# `#11` 带预热 `target/` 的热 Fork（Hot Fork）评估报告

> **评估结论**：**拒绝跨 VM 内存快照热 Fork（Option A / C1），坚持 [ADR-003](../boxd-docs/01-prd-and-decisions.md) 红线**。在并行测试矩阵场景下，推荐采用 **Option B（预热干净 `target/` 盘 `btrfs reflink` CoW 快照 + ~1.0s 冷启 Fork + `#9` 可写分支 `sccache` 命名空间）**，并结合宿主机内存边界（当前 `7.8 GiB` vs 扩容 `10–12 GiB`）选择单机 `cargo nextest` 或 2–3 路 CoW 分片并发。

---

## 1. 背景与问题定义（并行测试矩阵场景）

随着 `boxd`（`v2.7`，commit `fb11457`）在 `boxd-l1` 上承载 `medivhc/nexus-next` 等中大型 Rust / WASM / Android 工程的自动化开发与验证，Agent 与 CI 场景提出了**并行测试矩阵（Parallel Test Matrix）**需求：

1. **大仓库分片加速**：将耗时的 `cargo nextest run`、多 crate 集成测试或端到端浏览器/服务测试（例如 Playwright / 端口冲突测试）拆分为 2–4 个独立沙箱并行执行（`--partition count:i/N` 或按子系统拆分为 Native / `wasm32` / Android）。
2. **复用预热 `/data/workspace/target/`**：目标仓库已通过 `warmup_project_impl` 或 `warmup_repo_template` 完成依赖拉取与预编译，`/data/workspace/target/`（以及 `v2.2` 起默认落盘的 `CARGO_HOME=/data/cargo`）已包含数 GiB 编译产物。Agent 希望从一台已预热甚至已执行完初始化的 VM 快速分裂出 2–4 台子 VM 并发跑测试，**同时避免每台子 VM 重复冷编译或破坏并行测试之间的隔离性**。
3. **核心争议**：当前 `boxd` 对跨 VM Fork 仅支持 `fsfreeze` + `btrfs reflink` 磁盘 CoW + Firecracker 冷启动（约 `1.0–1.1s`），而同机休眠恢复（`Paused -> Running`）实测仅需 `~212 ms`。是否应当引入**跨 VM 内存快照热 Fork（Hot Fork）**以省去约 `0.8s` 的冷启动时间？

---

## 2. 现状基线：ADR-003 与 Firecracker `v1.19.0` 底层机制

在现网 `boxd` 代码与 `boxd-l1`（Firecracker `v1.19.0` + `vmlinux-6.1.155` + `btrfs` `/var/lib/boxd/storage`）中，**磁盘 CoW Fork** 与 **同机内存快照** 的执行路径被严格隔离：

### 2.1 跨 VM Fork 基线（`fork_vm_impl` — 纯磁盘 CoW + 冷启动）

`crates/boxd-api/src/lib.rs` 中的 `fork_vm_impl` 执行以下不可变序列：

1. **容量准入（`ensure_memory_capacity`）**：检查 `BOXD_MAX_RUNNING_MEM_MIB`（现网 `6144`）与 `BOXD_MAX_RUNNING_VMS`（现网 `4`），必要时先驱逐无租约的空闲 VM。
2. **源盘静默与冻结（`GuestVsockClient::with_fsfreeze`）**：通过 `AF_VSOCK :5000` 调用 `boxd-guest`（`crates/boxd-guest/src/main.rs`）对 `/data` 执行 `ioctl(FIFREEZE)`；无论成功或超时，`thaw_with_retry` 均保证重试 `FITHAW` 防止源机死锁。
3. **`btrfs reflink` 瞬时克隆（`BtrfsReflinkBackend`）**：`crates/boxd-foundation/src/storage.rs` 调用 `cp --reflink=always` 对源 `/data` 镜像拍快照并克隆出 `count` 份子卷（现网实测：单次快照 **`16 ms`**，2 份 Fork 克隆总计 **`26 ms`**，L1 内存仅增加 **`+43 MiB`**）。
4. **独立冷启动（`FirecrackerManager::start_vm`）**：为每台子 VM 分配全新的 `guest_cid`（`next_cid`）、独立的 `net_slot`（`2..=250`）、`guest_mac`（`06:00:ac:10:00:<slot>`）、`guest_ip`（`172.16.0.<slot>`）及独立 `tap`（优先从 4-TAP 预创建池 `bxpool*` 领取），挂载**共享只读 rootfs**（如 `dev-full-v1.ext4`）+ **各自独立的 CoW `/data` 盘**，执行内核引导与 `/sbin/boxd-init`。
   - **实测冷启动耗时**：20× 嵌套 KVM 冒烟测试 **`p50 = 975 ms` / `p95 = 1029 ms` / `avg = 981.4 ms`**（[p0-validation-report.md](./p0-validation-report.md) §6）；完整 `dev-full-v1.ext4` + `boxd-guest` vsock `/health` 就绪约 **`1053–1100 ms`**（含 `with_fsfreeze` 全链路）。

### 2.2 同机 `zstd` 内存快照基线（`snapshot_and_stop` / `restore_from_memory_snapshot`）

`crates/boxd-foundation/src/runtime.rs` 与 `fc_api.rs` 实现了 [ADR-003](../boxd-docs/01-prd-and-decisions.md) 严格限定的**单机原地休眠/恢复**链路：

- **休眠（`snapshot_and_stop`）**：调用 `FirecrackerApiClient::pause`（`PATCH /vm {"state":"Paused"}`）与 `create_snapshot`（`PUT /snapshot/create` 导出 `vmstate` + `mem.bin`），使用 `zstd -1 -T2 --rm` 压缩写入权限 `0700` 的 `/var/lib/boxd/storage/mem-snapshots/<vm_id>/`，随后**直接销毁该 VM 的 `tap` 设备**（`vm.stop()`），防止恢复前被其他活跃 VM 占用同一 `host_dev_name`。实测 `512 MiB` VM 休眠耗时 **`541 ms`**（压缩至 `17 MiB`，约 30×）。
- **恢复（`restore_from_memory_snapshot`）**：校验 `MemSnapshotMeta`（记录了原 `vm_id`、`guest_cid`、`net_slot`、`tap_name`、`guest_ip`、`vm_dir`），先 `zstd -d` 解压 `mem.bin`，重建完全一致的 `tap` 并回填 `used_slots`，调用 `FirecrackerApiClient::load_snapshot`（`PUT /snapshot/load`，`enable_diff_snapshots = false`）恢复运行并删除快照目录。实测热恢复耗时 **`212 ms`**。
- **时钟兜底（`N10`）**：`resume_vm_impl` 恢复后立即经 vsock 执行 `date -u -s @{now_unix}` 校准被快照冻结的 Guest UTC 时钟。

| 机制 | `boxd` 现网实现 | 实测耗时 | 适用范围 |
| :--- | :--- | :--- | :--- |
| **磁盘 CoW + 冷启动** | `fork_vm_impl` + `with_fsfreeze` + `btrfs reflink` + `start_vm` | `16–26 ms` 克隆 + `~975–1100 ms` 启动 | **跨 VM 克隆 / Fork / Warmup 模板** |
| **内存快照休眠/恢复** | `snapshot_and_stop` + `restore_from_memory_snapshot` | `541 ms` 休眠 / `212 ms` 恢复 | **仅限同一 VM 原地 Pause/Resume（ADR-003）** |

---

## 3. 跨 VM 内存快照热 Fork 的深度风险分析

若突破 ADR-003 约束，将同一份 Firecracker `vmstate` + `mem.bin`（或 `uffd` 按需分页）直接克隆出 2–4 台并发子 VM，将在安全、网络、存储与运行时正确性上引入以下 5 类系统性缺陷：

### 3.1 CSPRNG 熵重放（`VMGenID` 无法挽救用户态 PRNG）

- **内核层 vs 用户态边界**：Firecracker `v1.19.0` 修复了 `VMGenID` HID 缺陷（#5760），恢复快照时 `VMGenID` 变更可通知 Linux 内核 CRNG 重新混入熵池（使之后的 `getrandom()` / `/dev/urandom` 分叉）。然而 Firecracker 官方文档（`docs/snapshotting/random-for-clones.md`，亦为 ADR-003 直接依据）明确指出：**`VMGenID` 无法重置已经在 Guest 用户态进程堆/TLS 中初始化完成的 PRNG 状态**。
- **受影响组件**：
  - **OpenSSL / BoringSSL / `ring`**：已在内存中的 `RAND_bytes` / DRBG 状态在多个克隆 VM 中完全一致。
  - **Rust `rand::thread_rng()`（`ThreadRng`）**：每个线程在 TLS 持有 ChaCha12 状态且仅每 64 KiB 或 fork 检测 reseed，跨 VM 内存克隆不触发进程 `pthread_atfork`，导致所有克隆 VM 的测试进程产出完全相同的随机 UUID、临时端口、加密 nonce。
  - **glibc `arc4random()` 与 TLS/QUIC Nonce**：在 `nexus-next` 的 TLS / QUIC / Wire 协议集成测试中，重复的随机数或 AEAD（AES-GCM / ChaCha20-Poly1305）nonce 可直接导致密钥流还原或会话测试出现不可复现的状态碰撞。

### 3.2 网络与 `AF_VSOCK` 身份冲突（`vmstate` 硬编码拓扑）

在 `boxd` 现网实现中（`crates/boxd-foundation/src/runtime.rs`、`net.rs`、`firecracker.rs`），每台 MicroVM 的 L2 网络身份与 `vsock` 标识在冷启动时通过 `FirecrackerVmConfig::dual_disk` 与内核 `CONFIG_IP_PNP`（`ip=172.16.0.<slot>::172.16.0.1:255.255.255.0::eth0:off`）固化，并在 `snapshot_and_stop` 时被写入 Firecracker 的二进制 `vmstate` 与 `MemSnapshotMeta`：

- **L2 桥接层冲突（`br-boxd-l2`）**：`vmstate` 内硬编码了 `host_dev_name`（`tap...` 或 `bxpool*`）、`guest_mac`（`06:00:ac:10:00:<slot>`）以及 Guest 内核网络栈内存中的 `eth0` IPv4 地址 `172.16.0.<slot>`、ARP 表与路由表。同一份 `vmstate` 恢复到 2 台并发 VM 时：
  1. 两台 Firecracker 无法同时打开同一个宿主 `tap`；
  2. 即使为 Firecracker 补丁增加 `network_overrides` 更换宿主 `tap` 与 `guest_mac`，**Guest Linux 内核内存里的 `eth0` IP 仍然全都是同一个 `172.16.0.<slot>`**；挂载在同一网桥 `br-boxd-l2`（`172.16.0.1/24`）下会立即触发 ARP 劫持与回包错乱，直接打断 `rustfs`（`172.16.0.1:9000` / 代理 `9002`）、`boxd-cred-proxy`（`172.16.0.1:7421`）、`boxd-ssh`（`ssh_gateway`）和出网 NAT（`scripts/l1-setup-l2-net.sh`）。
- **`AF_VSOCK` CID 与 UDS 冲突**：`vmstate` 同样固化了 `guest_cid` 与 `vsock.sock` 路径（必须 < 107 字节以适配 `sockaddr_un`）。跨 VM 克隆必须依赖 Firecracker `#5323` `vsock_override` 在加载时逐台重写 `uds_path` 与 `guest_cid`（否则同一 L1 主机内核 `vhost-vsock` 驱动会拒绝重复 CID 或串流）。

### 3.3 内存级凭据与秘密泄露（`/run/secrets` 与环境变量克隆）

- **Guest `tmpfs` 内存盘落入 `mem.bin.zst`**：由 `/sbin/boxd-init`（`scripts/l1-build-dev-full.sh`）挂载的 `/run/secrets`（`tmpfs, size=4M, mode=0700`）与 `/tmp`（`tmpfs, size=512M, mode=1777`）完全驻留于 Guest RAM。`POST /v1/vms/:id/secrets` 写入的单仓 PAT、SSH agent 密钥、以及 `#9` 写入的分支可写 `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`（或进程环境变量 / `sccache` 守护进程堆内存中的凭据）都会随内存快照被原封不动复制进每一台子 VM。
- **违反安全隔离实证**：[p0-validation-report.md](./p0-validation-report.md) §7 已专门验证冷启 Fork 下子 VM 不继承源 VM `/run/secrets/test_pat`（`SECRET_ISOLATED_OK`），且 ADR-008 与 `#9` 要求凭据严格按 VM/会话最小权限隔离。若启用内存热 Fork，只要源 VM 在打快照前接触过任意密钥或 capability token，所有后续衍生沙箱均可直接从内存读取该密钥。

### 3.4 活跃 Socket、Cargo 文件锁与脏页缓存损坏

1. **Cargo `.cargo-lock` 与 `.package-cache` 锁遗传**：`v2.2` 起 `CARGO_HOME=/data/cargo` 位于可写 `/data` 盘。若源 VM 在运行 `cargo` 构建或尚未完全退出时打内存快照，Guest 内核 `struct file_lock` 记录的 `.cargo-lock` / `.package-cache` 建议锁（`flock`/`fcntl`）、半写入的 `target/` 指纹文件、以及 `sccache` 在 `/tmp` 监听的本地 Unix/TCP socket 都会被克隆到所有子 VM。
2. **开放连接与 `boxd-guest` 状态复制**：源 VM 内已建立的 TCP 连接（至 `rustfs`、镜像源或 `sshd` 会话）在克隆后会携带相同的 TCP 四元组与序列号，发送任意包即触发对端 `RST`；`boxd-guest` 进程内部的 `ACTIVE_EXECS`（`exec_id -> pgid`）与 `/tmp/boxd-logs/` 上下文也会在子 VM 中产生幽灵状态。
3. **脏页缓存与 ext4 日志撕裂**：`FirecrackerApiClient::create_snapshot` 仅暂停 vCPU 并导出 RAM，**不会自动在 Guest 内执行 `sync` + `FIFREEZE`**。如果对挂载可写 `/data` 的运行中 VM 同时做内存快照与 `btrfs reflink` CoW 克隆，子 VM 内存中的 ext4 脏页、buffer heads 与 `/data` 块设备上的 journal 事务若存在哪怕微秒级时间差，即可导致 ext4 日志校验错误或静默丢文件——`boxd` 早在 `v1/v2.2` 演进中就已在 `warmup_project_impl` 与 `snapshot_vm_impl`（`N9`）亲历过未 `sync` + `fsfreeze` 导致的脏页丢文件问题。

### 3.5 `kvmclock` 跳变与嵌套 KVM 下 `uffd` 稳定性

- **时钟冻结引发构建与鉴权异常**：内存快照会冻结 Guest 墙钟（`CLOCK_REALTIME`），若未经同步，Cargo 对比 `/data/workspace/target/` 文件 `mtime` 会发生时间倒流/误判（触发全量重编或跳过必要重编），TLS 证书校验与 S3 SigV4 请求（15 分钟时间窗）亦会报错。虽然 `resume_vm_impl`（`N10`）通过 vsock 执行 `date -u -s` 校准了墙钟，但用户态长期持有 `CLOCK_MONOTONIC` 与 `CLOCK_REALTIME` 差值的定时器仍可能发生跳变。
- **`uffd` 与三层嵌套 KVM 风险**：`boxd-l1` 运行在 L0（Ubuntu 20.04 `5.15`）→ L1（Ubuntu 24.04 `6.8`）→ L2（Firecracker `v1.19.0` + `6.1.155`）的三层嵌套 KVM 环境中。Firecracker 官方（`docs/prod-host-setup.md:228-237`）将嵌套 KVM 标注为 *"not well tested"*，且 `uffd` / `virtio-mem` 在 `v1.19.0` 之前持续修复边界 Bug（ADR-003）。当前 `boxd` 采用全量 `zstd -d` 加载 `mem.bin` 以规避 `uffd` 复杂性；若为热 Fork 引入 `uffd` 缺页服务进程，在 `7.8 GiB` L1 主机和 `OOMPolicy=continue` 策略下，一旦 `uffd` 进程受内存挤压或发生嵌套 KVM 页错误阻塞，会直接导致整组并发 L2 卡死。

---

## 4. 方案对比与量化取舍（Option A / B / C）

针对“携带预热 `/data/workspace/target/` 执行 2–4 路并行测试矩阵”的场景，对比以下三种工程方案：

| 评估维度 | **Option A：跨 VM 内存快照热 Fork**（`vmstate` + `mem.bin`/`uffd`） | **Option B（推荐）：预热干净 `target/` CoW 快照 + 冷启 Fork + `#9` 可写分支 `sccache`** | **Option C1：Post-Init 无状态干净模板内存快照** / **Option C2：单 VM `cargo nextest` vs 多 VM 分片** |
| :--- | :--- | :--- | :--- |
| **单 VM 克隆 + 就绪耗时** | ~`212 ms` 内存加载 + `zstd -d` + Guest IP/时钟/PRNG 重置，实际约 **`350–500 ms`** | `16–26 ms` (`btrfs reflink`) + `~975–1088 ms` 冷启（实测 E2E **`~1.1 s`**） | **C1**：约 **`350–500 ms`**（仍需重写 `eth0` IP 与 CID）<br>**C2（单 VM）**：**`0 ms`** Fork 开销（直接复用现有 VM） |
| **对 20s–300s 测试矩阵的总收益** | 相比 Option B 仅节省 **`~0.6–0.7 s`**（占比 **`< 0.3%–3.5%`**） | 1.1s 固定开销在 30–300s 矩阵中可忽略不计 | C1 同样仅省 `< 0.7s`；C2 省去启动与多内核内存重复 |
| **内存隔离与 CSPRNG 安全性** | **高危不合格**（用户态 PRNG 重放、TLS/QUIC nonce 碰撞、`/run/secrets` 泄露） | **100% 隔离**（全新 Linux 内核 + 全新用户态进程 + 空 `/run/secrets` `tmpfs`） | **C1**：无 `/run/secrets`，但 `boxd-guest`/libc PRNG 仍重复，且违反 ADR-003<br>**C2**：单 VM 内天然隔离或由进程级隔离承担 |
| **网络 / vsock / 锁与磁盘一致性** | **高危**（`eth0` IP 撞车、需魔改 Firecracker overrides + Guest 网络重配、`ext4` 脏页/锁风险） | **原生安全**（`with_fsfreeze` 保证磁盘一致；每台 VM 独立 `net_slot`/`MAC`/`TAP`/`CID`） | **C1**：仍需维护 `network_overrides`/`vsock_override` + Guest IP 重置<br>**C2**：零多机网络协调成本 |
| **L1 宿主机内存开销（7.8 GiB 现网）** | 若无共享 RO `uffd` 后端，每台独立分配 `mem_mib`；即使有 `uffd`，Rust 测试编译也很快触发大量匿名页 CoW 写分裂 | 共享只读 `dev-full-v1.ext4` **零拷贝复用宿主机页缓存**（ADR-005）；各 VM 仅按真实工作集占用 KVM RAM | **C2（1× 4096 MiB）** 在 7.8 GiB 现网下**避免 2–4 份 Linux 内核与多份 `cargo`/`rustc` 常驻堆重复开销** |
| **工程复杂度与维护成本** | 极高（需自研 `uffd` 服务端、魔改 `fc_api.rs`/Guest 网络热重配、持续背负 ADR-003 破坏风险） | **极低**（100% 复用现有 `fork_vm_impl`、`warmup_*`、`#9` 分支 `sccache` 隔离） | **C1**：中高（收益不成比例）<br>**C2**：零改造成本 |
| **结论** | **明确拒绝（Reject）** | **推荐作为并行测试矩阵标准方案（Adopt）** | **C1 拒绝；C2 作为 7.8 GiB 低内存宿主默认并发策略** |

### 4.1 为什么 Option B 足以胜任“带 `target/` 预热矩阵”？

1. **大头耗时在编译与测试执行，不在 VM 引导**：一次 `medivhc/nexus-next` 局部编译测试在冷 `target/` + RO `sccache` 下实测需 `26.7 s`（[p0-validation-report.md](./p0-validation-report.md) §16），完整测试矩阵通常在 `30 s – 300 s`。`fork_vm_impl` 的 `~1.1 s` 冷启动仅占 **0.3% – 3.5%**，用极其脆弱的跨 VM 内存状态去换取 `~0.6 s` 毫无工程性价比。
2. **`btrfs reflink` 已解决最昂贵的磁盘与 `target/` 复制问题**：预热后的 `/data/workspace/target/` 与 `/data/cargo`（动辄 2–6 GiB）通过 `btrfs reflink` 只需 **`16–26 ms`** 即可 0 物理写入地派生给 2–4 台子 VM，每台子 VM 拥有逻辑独占、物理共享的增量磁盘空间。
3. **配合 `#9` 可写分支 `sccache` 消除增量编译冷区**：Warmup/模板产出共享只读底座，各测试分支 VM 通过 `172.16.0.1:9002` 读写各自隔离的 `projects/<project>/branches/<branch>/` 缓存前缀，并自动回落读取受保护的只读预热前缀（如 `medivhc-nexus-next/`），既防止测试脏物污染主线缓存，又保证测试 binary 新编译单元可在同分支重试间复用。

### 4.2 宿主机内存边界测算：7.8 GiB 现网 vs 10–12 GiB 扩容（Option C2 视角）

现网 `boxd-l1` 硬件为 `8 vCPU / 7.8 GiB RAM / 4.0 GiB swap`，配置 `BOXD_MAX_RUNNING_MEM_MIB=6144`、`BOXD_MAX_RUNNING_VMS=4`、`BuildSemaphore(2)`。在 `v2.2 A4` 经验中，单台 `2048 MiB` VM 在重型 Rust 编译/链接时极易触发 Guest OOM（因此才引入 `boxd-guest-setup` 自动挂载 4G `/data/.boxd-swapfile` 与 `CARGO_BUILD_JOBS = min(nproc, mem_gib)`）。

因此，**并行 VM 数量受限于宿主机可用 RAM，而非冷启动速度**：

- **场景 1：当前 `7.8 GiB` L1 主机（`BOXD_MAX_RUNNING_MEM_MIB=6144`）**
  - **4× `2048 MiB` VM（8192 MiB）**：直接超出 `6144 MiB` 准入上限，被 `ensure_memory_capacity` 拦截（自动驱逐或返回 `503 insufficient_host_memory`）。
  - **3× `2048 MiB` VM（6144 MiB）**：勉强通过准入，但 Guest 仅 2 GiB RAM 导致每个沙箱 `CARGO_BUILD_JOBS` 被限至 `2` 且频繁触发 `/data/.boxd-swapfile` 换页；同时 L1 仅剩 `~1.7 GiB` 给内核、Page Cache、`rustfs`、`boxd-server`、`nexus`，极易引发 L1 Swap 抖动。
  - **对比单机 `cargo nextest`（1× `4096 MiB` VM）**：独享 4–8 vCPU 调度、`CARGO_BUILD_JOBS=4`，仅保留 1 份 Guest 内核与 1 份 Cargo/Test 进程内存，**对于纯 CPU/Rust 单元测试矩阵，1× `4096 MiB` 单 VM 内 `cargo nextest` 往往快于 2–3 台小内存 Fork VM**；仅在需要强 OS/端口/文件隔离的集成测试时，建议最多 **2× `2048–3072 MiB`** CoW-Fork VM 并发（匹配 `BuildSemaphore(2)`）。
- **场景 2：L1 内存扩容至 `10–12 GiB`（建议 `BOXD_MAX_RUNNING_MEM_MIB=8192..=10240`，配套 `#8` Android 镜像）**
  - 可稳定支持 **2× `4096 MiB`**（`8192 MiB`）或 **3× `3072 MiB`**（`9216 MiB`）CoW-Fork VM 真并发跑矩阵测试（例如 1 台 `4096 MiB` 跑 `nextest` / Android NDK，另 1–2 台 `2048–3072 MiB` 跑 `wasm32` 与集成测试），L1 宿主机仍保留 `2–3 GiB` 页缓存余量，`btrfs reflink` + `dev-full-v1.ext4` 共享页缓存发挥最大效益。

---

## 5. 适用边界与最终推荐方案

### 5.1 适用边界矩阵（Decision Matrix）

| 场景特征 | 推荐执行策略 | 原因与约束 |
| :--- | :--- | :--- |
| **同机交互暂停 / 短暂等待 Agent 响应** | **原地内存快照**（`suspend_vm_impl` → `Paused` → `resume_vm_impl`） | 仅同 VM 恢复（`~212 ms`），符合 ADR-003；严禁将 `mem-snapshots/<vm_id>/` 复制给其他 VM |
| **纯 Rust 单元测试高并发分片（现网 `7.8 GiB` L1）** | **单台 `4096 MiB` VM + `cargo nextest run`**（依托预热模板启动） | 避免多 VM 重复占内存及 2G Swap 抖动，`CARGO_BUILD_JOBS=4` 吞吐最优 |
| **多分支/强隔离集成测试矩阵（如端口冲突、独立数据库、Playwright）** | **Option B**：预热 `target/` 模板 / `fork_vm_impl`（`with_fsfreeze` + `btrfs reflink` + 冷启）+ `#9` 分支 `sccache` | 现网 `7.8 GiB` 限 **2× `2048–3072 MiB`**；扩容 `10–12 GiB` 后支持 **2–3× `3072–4096 MiB`** 或 **4× 轻量集成 VM** |
| **携带活跃 `/run/secrets`、开放 Socket 或编译中状态的子机克隆** | **严格禁止内存克隆；仅允许清理凭据后走 `sync` + `fsfreeze` 磁盘 CoW** | 遵循 `warmup_project_impl` 规范：拍快照前移除 `/data/.boxd-sccache.env`，停机前 `sync` + `fsfreeze` |

### 5.2 最终落地建议（Actionable Summary）

1. **架构红线不松动**：维持 [ADR-003](../boxd-docs/01-prd-and-decisions.md) 不变，**不实现任何形式的跨 VM 内存快照热 Fork**（无论是直接 `load_snapshot` 还是自研 `uffd` 共享分页）。
2. **并行测试矩阵标准链路（Option B + `#9`）**：
   - 使用 `POST /v1/projects/:id/warmup` 或 `POST /v1/templates/warmup` 生成包含预热 `/data/workspace/target/` 与 `/data/cargo` 的干净 `btrfs` 快照（拍快照前自动清理 `/data/.boxd-sccache.env` 并执行 `sync` + `fsfreeze`）；
   - 或者在干净基线 VM 完成前置准备后调用 `POST /v1/vms/:id/fork`（`count = 2..=3`）通过 `with_fsfreeze` + `btrfs reflink` + ~1.0s 冷启动派生测试分片；
   - 为各分片按需启用 `#9` 的分支级可写 `sccache` 前缀（`172.16.0.1:9002`，只读回落共享预热缓存，严禁写入受保护主线前缀）。
3. **资源配套与扩容**：在现网 `7.8 GiB` `boxd-l1` 下，控制重型 Rust/Android 测试矩阵在单台 `4096 MiB` 或双机 `2048–3072 MiB` 边界内运行；后续将 `boxd-l1` 内存扩容至 **`10–12 GiB`**（同步调高 `BOXD_MAX_RUNNING_MEM_MIB` 至 `8192–10240`）后，即可无抖动释放 2–4 路 CoW 并行矩阵吞吐。
