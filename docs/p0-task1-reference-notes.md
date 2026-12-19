# P0 任务 1：开源参考仓库精读与模式提取

基于以下指定 commit 的源码核查结果（为避免污染主仓，克隆放在 scratch 目录）：

| 仓库 | Commit | 精读文件 | 提炼到 `boxd` 的直接设计 |
| :--- | :--- | :--- | :--- |
| `trailofbits/coop` | `5c52f7c3` | `src/firecracker_runtime.rs`, `src/vsock_proxy.rs`, `src/firecracker_jail.rs` | `CONNECT <port>\n` → 有界 `OK <host_port>\n`（≤64B）握手；poll 超时截止；区分瞬态（`ENOENT`/`ECONNREFUSED`）与永久错误（`EACCES`/`EPERM`/`ENOTDIR`/`ELOOP`/`InvalidHandshake`）；socket 路径控制在 `sockaddr_un` 108 字节以内（如 `/run/boxd/vms/<id>/vsock.sock`）。 |
| `e2b-dev/runtime` | `a925eb2` | `envd_vsock.go`, `snapshot.go`, `fsfreeze_pause_test.go` | `fsfreeze` 失败/超时也**必须**触发带重试的 `fsthaw` 回滚（防止内核已冻结但响应超时导致死锁）；仅在克隆源机保留运行时执行 `fsthaw`；避免使用延迟内存快照作为克隆源；拨号时防止 PID 复用竞态。 |
| `perplexityai/SPACE` | `9de8fe6` | `crates/l10_foundation/btrfs/src/lib.rs` | 无特权检测 btrfs 子卷：`is_dir() && ino == 256 && statfs == BTRFS_SUPER_MAGIC`；外部 `btrfs` CLI 调用均设超时上限与防重入保护；单向依赖分层 `foundation` → `domain` → `store` → `api` → `server`。 |
