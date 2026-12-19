# 03. MicroVM 运行时、双 CoW 存储抽象与两级休眠调度

> 导航：[总览](./README.md) | [01 PRD & ADR](./01-prd-and-decisions.md) | [02 隔离与安全](./02-infrastructure-and-security.md) | **03 运行时与存储** | [04 控制面与 MCP](./04-control-plane-api-and-mcp.md) | [05 适配与编译缓存](./05-onboarding-and-rust-build-cache.md) | [06 路线图与验证](./06-roadmap-and-validation-handoff.md)

## 1. 简化后的双盘 Firecracker `v1.19+` 实例模型

按照 [ADR-005](./01-prd-and-decisions.md)，所有 L2 MicroVM 共享 **1 个统一只读 `dev-full.ext4`（约 10–12 GB）**，内置 Debian/Ubuntu 基础系统、Rustup、Clang + `mold`、`sccache >= v0.21.0`、`cargo-nextest`、Node 22 + pnpm、`wasm-bindgen-cli`、精简版 Android NDK r27+、OpenJDK 21 与 WebKitGTK 依赖。全机只读共享意味着运行 100 台沙箱也只占 1 份物理磁盘与宿主机页缓存。

```json
{
  "boot-source": {
    "kernel_image_path": "/var/lib/boxd/kernels/vmlinux-fc-official-x86_64",
    "boot_args": "console=ttyS0 reboot=k panic=1 pci=off init=/sbin/boxd-init root=/dev/vda ro"
  },
  "drives": [
    {
      "drive_id": "rootfs",
      "path_on_host": "/var/lib/boxd/images/dev-full-v1.ext4",
      "is_root_device": true,
      "is_read_only": true
    },
    {
      "drive_id": "data",
      "path_on_host": "/var/lib/boxd/vms/vm-01j9x/data.img",
      "is_root_device": false,
      "is_read_only": false
    }
  ],
  "machine-config": {
    "vcpu_count": 4,
    "mem_size_mib": 8192,
    "smt": true,
    "track_dirty_pages": true
  },
  "vsock": {
    "guest_cid": 1001,
    "uds_path": "/run/boxd/vms/vm-01j9x/vsock.sock"
  },
  "network-interfaces": [
    {
      "iface_id": "eth0",
      "guest_mac": "06:00:ac:10:01:02",
      "host_dev_name": "tap-01j9x"
    }
  ]
}
```

> **版本红线**：锁定 Firecracker `>= v1.19.0`（详见 [README.md](./README.md)），确保已修复 `vsock_override`（#5323）、`vsock` RX 抑制（#6100）、`kvmclock` 跳变及 Linux 6.18+ 宿主启动性能回归。

## 2. 双 CoW 存储后端抽象（`CoWBackend` Trait）

按照 [ADR-004](./01-prd-and-decisions.md)，`boxd` 在 `crates/foundation/storage` 中抽象统一 `CoWBackend` 接口，解耦 ZFS zvol 与 btrfs reflink 两种实现，交由 [06-roadmap-and-validation-handoff.md](./06-roadmap-and-validation-handoff.md) 任务 4 在目标宿主机上实测选出默认后端：

```rust
#[async_trait]
pub trait CoWBackend: Send + Sync {
    async fn create_base_volume(&self, project_id: &str, size_gib: u32) -> Result<VolumeHandle>;
    async fn snapshot(&self, vol: &VolumeHandle, snap_name: &str) -> Result<SnapshotHandle>;
    async fn clone_from_snapshot(&self, snap: &SnapshotHandle, vm_id: &str) -> Result<VolumeHandle>;
    async fn rollback(&self, vol: &VolumeHandle, snap: &SnapshotHandle) -> Result<()>;
    async fn destroy(&self, vol: &VolumeHandle) -> Result<()>;
}
```

### 2.1 后端 A：`ZfsZvolBackend`（写放大调优与严禁项）
- **L0 → L1 虚拟盘**：200 GiB 数据盘使用预分配 `raw` 镜像 + `virtio-blk`（`cache=none, io=io_uring`）；若有第二块空闲 NVMe 优先直通给 L1。
- **L1 ZFS 参数**：建池 `ashift=12`，建卷强制 `volblocksize=4K`（对齐 ext4 块大小）、`compression=lz4`，对可重建的临时编译 `zvol` 设为 `sync=disabled` 消除 5 秒 `txg` 同步写放大。单盘 vdev 不受 RAIDZ 奇偶校验填充翻倍影响。
- **严禁项（来自 `aws-samples` 踩坑）**：**绝对禁止对 ZFS 卷做 `sparse` 稀疏块差分**（ZFS hole 粒度等于 `recordsize`，会用零覆盖基础镜像造成静默损坏），所有克隆必须走原生 `zfs snapshot` + `zfs clone` 或 `inplace`。

### 2.2 后端 B：`BtrfsReflinkBackend`（参考 `perplexityai/SPACE`）
- **核心优势**：使用 `cp --reflink=always` / `ioctl(FICLONE)` 对模板 ext4 文件做瞬时 CoW 克隆（`perplexityai/SPACE` 生产验证创建中位延迟 60 ms），且**没有 ZFS ARC 的固定内存占用**——对 32 GiB 物理机（L1 仅 20 GiB 内存）尤为友好。
- **适用边界**：单机场景无需实现 `SPACE` 跨节点 `btrfs send -p` 所需的确定性 UUIDv5 机制，直接使用本地 btrfs 子卷与 reflink 即可；挂载参数建议 `noatime,compress=zstd:1,nodatacow` 仅限非 CoW 临时文件，CoW 镜像文件保持标准 datacow。

### 2.3 Guest 内挂载约定
- `/data` 统一以 `noatime,commit=60` 挂载，项目源码与 `target/` 固定检出于 `/data/workspace`（配合 [05-onboarding-and-rust-build-cache.md](./05-onboarding-and-rust-build-cache.md) 的 `sccache` 缓存键对齐）。
- `/run/secrets` 挂载为 `tmpfs`（`size=4M,mode=0700`），VM 停止或打快照自动清空。

## 3. `boxd-guest` 与 `AF_VSOCK` 通信协议

参考 `e2b-dev/runtime`（`envd_vsock.go`）与 `trailofbits/coop`（`vsock_proxy.rs`），`boxd-guest` 作为轻量静态 Rust 二进制常驻 Guest，监听 `AF_VSOCK` 端口 `5000`：
- **宿主机拨号抽象**：宿主机 `boxd` 连接每台 VM 独立的 `/run/boxd/vms/<id>/vsock.sock`，发送 Firecracker 混合多路复用握手 `CONNECT 5000\n` 并校验 `OK <host_port>\n`，随后复用标准 HTTP/JSON-RPC 通道执行 `Exec`、`FsFreeze`、`FsThaw`、`InjectSecret`、`HealthCheck` 与 `ClockSync`。
- **吞吐边界硬约束（来自 Firecracker Discussion #5781）**：`AF_VSOCK` **仅用于控制面命令、小体量日志流与密钥注入**；任何大文件（`>= 64 MiB`）或构建产物传输必须走宿主机 HTTP 4 路并行接口或挂载块卷，避免在 Linux 6.18.52/7.1 前的内核上触发 `tokio-vsock` 吞吐瓶颈。

## 4. 克隆、Fork 与两级休眠防抖调度

严格隔离**“克隆/Fork 新机（纯磁盘 CoW 冷启动）”**与**“同机 Pause/Resume（Phase 2 内存快照）”**（见 [ADR-003](./01-prd-and-decisions.md)）：

| 操作类型 | 底层执行序列 | 预期耗时与安全保障 |
| :--- | :--- | :--- |
| **从预热快照克隆 / Native Fork** | 源机 `vsock FsFreeze` → `CoWBackend::snapshot` + `clone` → 源机 `FsThaw` → **冷启动新 Firecracker VM** → `vsock` 注入 `tmpfs` 凭据 | 约 **500ms–1.2s**；零 `VMGenID`/用户态 PRNG 熵重复、零 `ext4` Page Cache 损坏、零 TCP 序列号撞车 |
| **In-Place Restore（就地回滚）** | 停止 VM → `CoWBackend::rollback` → 冷启动 | 约 **1s**；保留原 VM ID、名称与访问入口 |
| **同机 Pause / Resume（Phase 2）** | 仅针对同一台 VM 落盘 `vmstate + mem.bin`（`zstd` 压缩），唤醒时走 `uffd` 按需分页 + `vsock_override` + `clock_realtime` | `< 500ms`；**仅限单机原地恢复，绝不复用为多机克隆** |

### 两级休眠降级与 LRU 防抖规则
1. **一级热休眠（`Paused`，保内存，Phase 2 启用）**：空闲 30 分钟（无终端/Agent 输入且 CPU `< 0.25 vCPU`，未持有有效 Activity Lease）或触发 LRU 换出时落盘 `mem.bin`。全局最多保留 **5–8 台**热休眠机（总 `mem.bin` 磁盘占用硬上限 30 GiB）。
2. **二级冷休眠（`Stopped`，仅保盘）**：Phase 1 空闲直接停机；Phase 2 热休眠超 **6 小时**或超出热休眠数量上限时，自动丢弃 `mem.bin` 降级为 `Stopped`（仅保留几百 MB CoW 增量盘），下次访问自动 `< 1.2s` 冷启动，彻底杜绝 200 GiB 专盘爆满。
3. **LRU 5 分钟防抖冷却期（Minimum Residency TTL）**：任何刚启动或刚唤醒的 VM，**至少 5 分钟内禁止被 LRU 换出**；若当前所有运行中 VM 均在冷却期内，新请求进入 FIFO 短队列等待而非强行踢出，消除 32 GiB 主机的 NVMe 乒乓抖动。
4. **并发编译信号量与预创建 `netns` 池**：
   - 全局 `tokio::sync::Semaphore` 限制同时运行重型 `cargo` 构建的槽位数（32G 机限 2 路，64G 机限 3 路），超额进入 FIFO 队列并通过 SSE 推送排队位置。
   - 参考 `vivek1504/agent-sandbox` 实测数据（per-VM `netns` 初始化占冷启动约 55 ms），Phase 2 在后台维护 4–8 个预配置好 `tap` 与 `nftables` 规则的空闲 `netns` 池，进一步压低冷启动延迟。
