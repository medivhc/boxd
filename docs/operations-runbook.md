# `boxd` 部署、运维与故障排查手册

> 覆盖从 L0 裸机到 L1 堡垒机再到 L2 沙箱池的完整重建、日常巡检、镜像维护与高频排障流程。国内镜像源选择请查阅 [china-mirrors.md](./china-mirrors.md)。

## 1. 从零部署全流程（脚本清单）

按以下顺序执行（所有脚本均在 `scripts/`）：

| 步骤 | 执行位置 | 脚本 / 操作 | 验证目标 |
| :---: | :--- | :--- | :--- |
| 1 | **L0** | `sudo bash scripts/l0-setup-nftables.sh` | 启用 `boxd_l0_guard`（含 `172.168.0.0/16` 与 `input` 链）并持久化 `/etc/nftables.conf` |
| 2 | **L0** | `bash scripts/l0-provision-l1.sh` | 创建 `virbr-boxd` 与 `boxd-l1`（Ubuntu 24.04，`8 vCPU / 6G / 30G+120G`，`io=native`） |
| 3 | **L1** | `bash scripts/l1-bootstrap.sh` | 安装 `Firecracker v1.19.0`、`sccache 0.21.0`、`btrfs`/`zfs` 工具、`rustfs 1.1.0` 与 `nexus 0.6.11` |
| 4 | **L1** | 格式化 `/dev/vdb` 为 `btrfs` 并挂载至 `/var/lib/boxd/storage` | `df -h /var/lib/boxd/storage` 可见 120G `btrfs` |
| 5 | **L1** | `bash scripts/l1-setup-l2-net.sh` + 启用 `deploy/boxd-l2-net.service` | 建立 `br-boxd-l2` (`172.16.0.1/24`)、隔离防火墙与 NAT masquerade |
| 6 | **L1** | `bash scripts/l1-build-guest-rootfs.sh`（极简 smoke 镜像） | 生成 `128M boxd-guest-rootfs.ext4` |
| 7 | **L1** | `bash scripts/l1-build-dev-full.sh` → `l1-install-rust-in-devfull.sh` → `l1-extend-devfull.sh` | 生成 `2.4G dev-full-v1.ext4`（含 Rust/wasm32/clang/mold/sccache/sshd/node/pnpm + 阿里 DNS） |
| 8 | **L1** | 运行 `python3 scripts/p0-task3-rustfs-iam-test.py` | 初始化 `boxd-sccache` 只读桶策略（缺失 `404` / 投毒 `403`） |
| 9 | **L0→L1** | `cargo build --release -p boxd-server -p boxd-guest` 并部署至 `/usr/local/bin/` | 安装并启用 `deploy/rustfs.service`、`deploy/boxd-server.service` |
| 10 | **L1** | 配置 `nexus` 入网并发布 `boxd-api` (`:7420`) 与 `boxd-ssh` (`:2222`) | `nexus ls boxd-l1` 可见双服务且健康检查可用 |

## 2. L1 常驻服务与凭据文件

| 服务 | 类型 | 监听地址 | 配置文件（权限 `0600`） |
| :--- | :--- | :--- | :--- |
| `boxd-l2-net.service` | system | `br-boxd-l2` (`172.16.0.1/24`) | [../deploy/boxd-l2-net.service](../deploy/boxd-l2-net.service) |
| `rustfs.service` | system | `172.16.0.1:9000` | `/etc/boxd/rustfs.env`（`RUSTFS_ACCESS_KEY`, `RUSTFS_SECRET_KEY`） |
| `boxd-server.service` | system | `127.0.0.1:7420`、`172.16.0.1:7421`、`127.0.0.1:2222` | `/etc/boxd/boxd.env`（`BOXD_API_TOKEN` 等） |
| `nexus.service` | user（linger） | P2P / 中继 | `~/.local/share/nexus`（或对应 state 目录） |

常用巡检命令：

```bash
# 服务状态
systemctl is-active boxd-l2-net rustfs boxd-server
XDG_RUNTIME_DIR=/run/user/$(id -u) systemctl --user is-active nexus

# 控制面水位与 TAP 池检查
curl -fsS http://127.0.0.1:7420/v1/stats | python3 -m json.tool
ip -o link show | grep -E "bxpool|tap" || echo "NO_TAPS"

# 实时日志
journalctl -u boxd-server -n 100 -f
journalctl -u rustfs -n 50 --no-pager

# 磁盘与内存水位
df -h / /var/lib/boxd/storage
free -h
```

## 3. 升级 `boxd-server` 二进制（标准发布流程）

```bash
# 在 L0 构建并验证测试
cargo test --workspace && cargo build --release -p boxd-server

# 推送并原子替换（确保没有正在运行的编译任务）
scp target/release/boxd-server boxd@192.168.133.10:/tmp/boxd-server.new
ssh boxd@192.168.133.10 '
  sudo systemctl stop boxd-server &&
  sudo install -m 0755 /tmp/boxd-server.new /usr/local/bin/boxd-server &&
  rm -f /tmp/boxd-server.new &&
  sudo systemctl start boxd-server &&
  sleep 1 &&
  curl -fsS http://127.0.0.1:7420/v1/stats
'
```

## 4. 维护 `dev-full-v1.ext4` 工具链镜像

每次通过 `chroot` 修改 `dev-full-v1.ext4`（例如升级 Node 22、安装 `cargo-nextest` 或 NDK）时，**务必遵守两条铁律**：

1. **先确认无运行中依赖该镜像的 L2 VM**（`GET /v1/stats` 中 `active_microvms == 0`）。
2. **卸载前强制恢复 `/etc/resolv.conf` 为阿里/腾讯公共 DNS**：否则若脚本曾拷贝 L1 的 `/etc/resolv.conf`，会残留 `nameserver 127.0.0.53`（systemd-resolved stub），导致所有新启动 L2 无法解析任何域名！
   ```bash
   sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'DNS'
   nameserver 223.5.5.5
   nameserver 119.29.29.29
   DNS
   ```

## 5. Nexus 服务发布与 `anchor` 单向受限 ACL 清单

在 `boxd-l1` 上发布服务（参考命令）：

```bash
export XDG_RUNTIME_DIR=/run/user/$(id -u)
nexus publish boxd-api --port 7420 --host 127.0.0.1 --proto http --env BOXD_API_URL=http://{addr}
nexus service health-check boxd-api --http-path /v1/health
nexus publish boxd-ssh --port 2222 --host 127.0.0.1 --proto tcp
nexus ls boxd-l1
```

> **安全必做（Phase 1.4，需在 `anchor` 执行）**：`boxd-l1`（节点 ID `a7c0c745`）为成员节点，无权修改名册/Vault/Agent 凭据（实测 `nexus vault put` 返回 `106`）。请在管理设备 **`anchor`** 上运行 [../scripts/anchor-setup-boxd-acl.sh](../scripts/anchor-setup-boxd-acl.sh) 完成三件事：
> 1. 将 `BOXD_API_TOKEN` 加密写入 Nexus Vault（条目名 `boxd-api-token`，仅同步给 `boxd-l1` 与授权客户端，可选 `--signed` 启用手机生物识别放行）。
> 2. 签发最小权限 `nxa1-` 凭据（`boxd-dev`，仅授予 `svc.connect@boxd-l1/svc/boxd-api`、`svc.connect@boxd-l1/svc/boxd-ssh`、`drive.read@*/drive/boxd-docs`，不授予 `term.exec@boxd-l1` 或其他设备访问）。
> 3. 客户端配合 [../scripts/boxd-vault-run.sh](../scripts/boxd-vault-run.sh) 通过 `nexus run --secret BOXD_API_TOKEN=vault:boxd-api-token` 零明文调用。
>
> ```bash
> # 在 anchor 上先预览，再实际执行：
> ./scripts/anchor-setup-boxd-acl.sh --dry-run
> ./scripts/anchor-setup-boxd-acl.sh --device <client-device> --token-from-ssh boxd@192.168.133.10
> ```
>
> **SSH 网关密钥维护**：`boxd-server` 首次以 `BOXD_SSH_MODE=gateway` 启动会自动生成 `/var/lib/boxd/ssh_host_ed25519_key(.pub)` 与 `/var/lib/boxd/ssh_guest_ed25519_key(.pub)`。重建 `dev-full-v1.ext4` 时，请务必将 `/var/lib/boxd/ssh_guest_ed25519_key.pub` 追加到镜像的 `/root/.ssh/authorized_keys`（权限 `0600`）。

## 6. 常见故障排查

| 现象 | 根因 | 排查与修复 |
| :--- | :--- | :--- |
| L2 中 `cargo` / `curl` 报 `Could not resolve host` | `dev-full-v1.ext4` 的 `/etc/resolv.conf` 残留 `127.0.0.53` | 停机后 loop 挂载镜像，将 `/etc/resolv.conf` 改为 `223.5.5.5` / `119.29.29.29` |
| `POST /v1/vms/:id/pause` 超时报 `os error 11` | 旧版 `fc_api.rs` 等待 EOF 而 Firecracker `micro_http` 保持长连接 | 已在 `7239620` 修复为按 `Content-Length` 精确读帧；确认运行的是最新版本 |
| `sccache` 写入模式报错退出 | 镜像默认导出 `SCCACHE_S3_NO_CREDENTIALS=true` | Warmup 命令前加 `unset SCCACHE_S3_NO_CREDENTIALS` |
| Warmup 快照后新克隆 VM 缺文件 | 未刷盘直接杀 Firecracker 丢失 ext4 脏页 | 已修复：停机拍快照前强制执行 `sync` + `fsfreeze()` |
| `boxd-guest` 报 `bash: applet not found` | 极简镜像使用 `busybox` 拒绝 `/bin/bash` 软链 | `boxd-guest` 已自动检测真实 `/bin/bash`，否则回退 `/bin/sh -c` |
| `libvirt` 启动 `boxd-l1` 报 `unknown disk io mode 'io_uring'` | Ubuntu 20.04 `libvirt 6.0` 不支持 `io_uring` | 使用 `io=native`（`BOXD_L1_DISK_IO=native`） |
| `rustfs` 下载源返回 HTTP 410 | 旧 `dl.min.io/server\|client` 已下线 | 使用 `docker.1ms.run/rustfs/rustfs:latest` 提取二进制 |
| `mem-snapshots/` 磁盘空间上涨 | 存在长时间处于 `paused` 的 VM（超过预期） | 后台 60s 巡检会在 `6h` 自动降级并删除快照；也可手工调 `POST /v1/vms/:id/resume` 后 `DELETE` 或检查 `GET /v1/stats` 的 `mem_snapshot_bytes` |
| 异常崩溃后残留 `tap*` 或 `bxpool*` | 进程被 `SIGKILL` 未执行优雅清理 | 确认无 `firecracker` 进程后执行 `ip -o link show \| grep -E 'tap\|bxpool'` 手动 `sudo ip link del <name>`，再重启 `boxd-server` 重建 4-TAP 池 |

## 7. 验收测试脚本清单

- **嵌套 KVM 20x 冷启动**：`scripts/p0-task2-fc-smoke.sh`（实测 `p50=975ms, p95=1029ms`）
- **`rustfs` 只读桶防投毒 + `sccache`**：`scripts/p0-task3-rustfs-iam-test.py`（缺失 `404`、投毒 `403`、`100.00%` 命中）
- **CoW 存储对比**：`scripts/p0-task4-cow-bench.sh`（`btrfs +43MiB` vs `ZFS +378MiB`）
- **全量控制面单元测试**：`cargo test --workspace`（当前 `12/12 PASSED`）
