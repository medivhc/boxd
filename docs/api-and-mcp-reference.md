# `boxd` REST API、`cred-proxy`、SSE 与 MCP 参考手册

> 默认控制面地址：`http://127.0.0.1:7420`（L1 回环；Nexus 服务 `boxd-l1/boxd-api`）。  
> 鉴权头：`Authorization: Bearer <token>` 或 `X-API-Key: <token>`（支持主静态令牌 `BOXD_API_TOKEN`，以及由主令牌签发的短期受限子令牌 **`bxd_...`**，仅存 SHA-256 哈希）。

## 1. 公开端点（无需鉴权）

| 方法 | 路径 | 说明 | 关键返回字段 |
| :--- | :--- | :--- | :--- |
| `GET` | `/v1/health` | 存活与健康检查（Nexus 探针使用） | `status`, `api_version` (`"2.7"`), `runtime_mode`, `active_microvms`, `storage_backend`, `build_slots_{available,capacity}`, `build_queue_depth`, `build_avg_duration_ms`, `estimated_wait_secs` |
| `GET` | `/v1/stats` | 控制台聚合水位（无敏感数据） | `api_version` (`"2.7"`), `vms.{total,running,paused,stopped}`, `active_microvms`, `running_mem_mib`, `max_running_mem_mib`, `max_running_vms`, `projects`, `build_slots_{available,capacity}`, `build_queue_depth`, `build_avg_duration_ms`, `estimated_wait_secs`, `tap_pool_{available,capacity}`, `mem_snapshot_bytes`, `max_mem_snapshot_bytes`, `max_paused_vms`, `min_residency_secs`, `idle_pause_secs`, `paused_stop_secs`, `max_concurrent_builds`, `auto_resume`, `auto_resume_from_stopped`, `pinned_ssh_vm` |
| `GET` | `/ui` | 嵌入式单页 Web 控制台 | `text/html` |

## 2. 受保护 REST 端点（主令牌 `BOXD_API_TOKEN` 或受限子令牌 `bxd_...`）

### 2.0 多会话受限子令牌（v2.4，仅主令牌可管理）

| 方法 | 路径 | 请求体 | 成功状态 | 返回说明 |
| :--- | :--- | :--- | :---: | :--- |
| `POST` | `/v1/tokens` | `{ "label", "owner?", "project_id?", "allowed_vm_ids?", "scopes?", "ttl_secs?" }` | `201` | 签发 `bxd_...` 子令牌（明文仅返回一次，库内仅存 SHA-256）；默认 `scopes=["*"]`（支持 `read`/`exec`/`write`/`delete`/`*`） |
| `GET` | `/v1/tokens` | - | `200` | 列出所有子令牌元数据（不含明文与哈希） |
| `DELETE` | `/v1/tokens/:id` | - | `200` | 立即吊销子令牌（后续请求返回 `401`） |

> **隔离语义**：子令牌访问非本人/非项目/非白名单 VM 时一律返回 `403`（且忽略 `X-Override-Owner`）；不能签发子令牌、改项目配方、改全局 SSH Pin 或订阅 `/v1/events/stream`。主令牌请求若带 `X-Boxd-Owner` 且目标 VM 属于其他会话，返回 `409 Conflict`（显式传 `X-Override-Owner: 1` 可接管）。

### 2.1 项目配方、预热与原子编号（v2.4）

| 方法 | 路径 | 请求体 | 成功状态 | 返回说明 |
| :--- | :--- | :--- | :---: | :--- |
| `GET` | `/v1/projects` | - | `200` | `{ "projects": [{ "id", "repo_url", "last_fingerprint" }] }`（子令牌自动按绑定项目过滤） |
| `POST` | `/v1/projects` | `{ "spec_toml": "..." }` | `200` | 仅主令牌；校验并写入 SQLite（要求 `workdir == "/data/workspace"`） |
| `POST` | `/v1/projects/:id/warmup` | `{}` | `202` | 返回 `{ "operationId", "projectId", "status": "accepted" }`；后台拉起 Warmup L2（自动 `unset SCCACHE_S3_NO_CREDENTIALS`），执行 `warmup.steps` → `sync` + `fsfreeze` → `btrfs` 快照 |
| `GET` | `/v1/projects/:id/counters` | - | `200` | 列出该项目下所有原子编号计数器 |
| `GET` | `/v1/projects/:id/counters/:name` | - | `200` | 查看指定计数器当前值（未初始化返回 `0`） |
| `POST` | `/v1/projects/:id/counters/:name/next` | 可选 `{ "prefix": "R", "min_value": 272 }` | `200` | 原子递增并返回 `{ "projectId", "name", "value", "formatted": "R272", "updatedAt" }`（杜绝多会话 `R` 编号撞号） |
| `PUT` | `/v1/projects/:id/counters/:name` | `{ "value": 300, "force": false }` | `200` | 设置/抬高计数器下限（回退需主令牌 + `force: true`，否则 `409`） |
| `GET` | `/v1/operations/:id` | - | `200` | 返回 `OperationRecord`（`status`: `accepted` / `running` / `succeeded` / `failed`, `result_json`） |
| `GET` | `/v1/templates` | - | `200` | 列出动态 `repo@ref` 预热模板（`id`, `repo_url`, `git_ref`, `resolved_commit`, `status`） |
| `POST` | `/v1/templates/warmup` | `{ "repo": "https://...", "ref": "main", "vcpus?": 4, "mem_mib?": 2048 }` | `202` | 异步构建 `repo@ref` CoW 模板快照，后续 `POST /v1/vms` 传相同 `repo`/`ref` 秒级克隆 |

### 2.2 沙箱生命周期

| 方法 | 路径 | 请求头 / 请求体 | 成功状态 | 说明 |
| :--- | :--- | :--- | :---: | :--- |
| `GET` | `/v1/vms` | 查询参数 `owner?`, `label?`（`k=v` 或 `k`） | `200` | `{ "vms": [{ "vmId", "id", "name", "project_id", "state", "owner", "labels", "created_by", "token_id", "lease_expires_at", "lease_expiring_soon", "vm": VmRecord, "remaining_cooldown_secs" }] }`（子令牌强制仅返回授权范围内 VM） |
| `POST` | `/v1/vms` | 可选头 `Idempotency-Key`, `X-Boxd-Owner`；体 `{ "project_id", "name?", "branch?", "vcpus?", "mem_mib?", "setup_cmd?", "owner?", "labels?", "repo?", "ref?" }` | `202` / `503` | 优先克隆匹配的 `repo@ref` 模板（未命中回退新建卷 + shallow clone）；内存准入控制超水位先自动休眠无租约空闲 VM，否则返回 `503 insufficient_host_memory` |
| `GET` | `/v1/vms/:id` | - | `200` | 返回单个 `VmRecord`；不存在返回 `404` |
| `DELETE` | `/v1/vms/:id` | **必选头** `X-Confirm-Delete: <id或name>` | `200` | 缺头/不匹配返回 `409`；停进程、删内存快照、吊销 `cred-proxy` 令牌、销毁卷，保留历史日志 |
| `GET` | `/v1/vms/:id/snapshots` | - | `200` | `{ "snapshots": [SnapshotRecord] }` |
| `POST` | `/v1/vms/:id/snapshots` | `{ "name": "snap-a" }` | `201` | 先执行 `sync` + `fsfreeze` 再创建命名 CoW 磁盘快照，返回 `synced: true` |
| `POST` | `/v1/vms/:id/fork` | `{ "count": 1 }` | `202` | 执行 `sync` + `fsfreeze` 后通过 CoW 磁盘冷启 Fork 出 `count` 台独立沙箱（不复制内存或 `/run/secrets`） |
| `POST` | `/v1/vms/:id/restore` | 可选 `{ "snapshot_name": "..." }` | `202` | 停机并原地回滚磁盘至指定/最新快照后重启 |
| `POST` | `/v1/vms/:id/suspend` | - | `200` | 未达上限（`max_paused_vms=4`, `15 GiB`）时拍同 VM `zstd` 内存快照进入 `paused`，否则停机保留盘进入 `stopped`；返回 `{ "vmId", "state", "mode", "snapshotBytes" }` |
| `POST` | `/v1/vms/:id/resume` | - | `200` | 内存快照热恢复并自动同步客机 UTC 时钟（`clockSynced: true`），否则冷启 |
| `POST` | `/v1/vms/:id/pause` | - | `200` | 直接经 Firecracker `api.sock` 执行 `PATCH /vm { "state": "Paused" }` |
| `POST` | `/v1/vms/:id/unpause` | - | `200` | 直接经 Firecracker `api.sock` 执行 `PATCH /vm { "state": "Resumed" }` |

### 2.3 执行、SSH、文件、日志与租约

| 方法 | 路径 | 请求体 / 查询参数 | 成功状态 | 说明 |
| :--- | :--- | :--- | :---: | :--- |
| `POST` | `/v1/vms/:id/exec` | 可选头 `Idempotency-Key`（异步去重）；体 `{ "cmd": "...", "is_build": false, "async": false, "timeout_secs": null, "detach": false, "detach_on_timeout": false }` | `200` / `202` / `504` | 自动唤醒 `paused`/`stopped` VM；`detach_on_timeout: true` 时同步超 `timeout_secs` 不杀进程并自动转为后台 `taskId` 返回 `202`（`promotedToTask: true`）；`is_build: true` 返回 `timing`、`queuePosition`、`estimatedWaitSecs` 与最佳努力 `sccache` 命中率统计 |
| `GET` | `/v1/tasks` | 查询参数 `vm_id`, `status`, `limit` | `200` | `{ "tasks": [ExecTaskRecord] }`（含 `stdout_total_bytes`、`stdout_truncated`、`stderr_total_bytes`、`stderr_truncated`） |
| `DELETE` | `/v1/tasks` | - | `200` | 清理所有已结束（非 `queued`/`running`）任务记录 |
| `GET` | `/v1/vms/:id/tasks` | 查询参数 `limit` | `200` | `{ "tasks": [ExecTaskRecord] }`（每 VM 自动最多留存 200 条） |
| `DELETE` | `/v1/vms/:id/tasks` | - | `200` | 清理该 VM 所有已结束任务记录 |
| `GET` | `/v1/tasks/:task_id` | - | `200` | 返回异步任务状态与输出（含 `stdout_truncated`、`stdout_total_bytes`、`stderr_truncated`、`stderr_total_bytes`） |
| `GET` | `/v1/tasks/:task_id/log` | 查询参数 `offset=0`, `limit=65536`, `stream=stdout\|stderr` | `200` | 增量读取任务日志（运行中实时读 `/tmp/boxd-logs/<task_id>.{out,err}`，结束后读 SQLite），返回 `live`, `offset`, `nextOffset`, `totalBytes`, `eof`, `content` |
| `POST` | `/v1/tasks/:task_id/cancel` | - | `200` | 取消任务并向 Guest `exec_id` 进程组发送 `SIGTERM`→`SIGKILL` |
| `GET` | `/v1/vms/:id/ssh` | - | `200` | `{ "vmId", "user": "<vm_id>", "legacyUser": "root", "routing": "username", "command": "ssh -p 2222 <vm_id>@127.0.0.1", "host": "127.0.0.1", "port": 2222, "guestIp", "pinned", "nexusService": "boxd-l1/boxd-ssh" }` |
| `POST` | `/v1/vms/:id/ssh/pin` | - | `200` | 将 `127.0.0.1:2222` SSH 中继钉住到指定 VM |
| `GET` | `/v1/ssh/pin` | - | `200` | 查询当前钉住的 VM ID |
| `POST` | `/v1/ssh/pin` | `{ "vm_id": "vm-xxx" }`（为空/null 则取消） | `200` | 对称设置/取消 `127.0.0.1:2222` 钉住目标 |
| `DELETE` | `/v1/ssh/pin` | - | `200` | 取消钉住，恢复路由到最新活跃 VM |
| `GET` | `/v1/vms/:id/files` | 查询参数 `path`（限 `/data/`），`offset`（默认 `0`），`limit`（默认 `65536`，上限 `524288`） | `200` | 返回 `{ vmId, path, content, offset, limit, totalBytes, truncated }` |
| `PUT` | `/v1/vms/:id/files` | `{ "path": "/data/workspace/...", "content": "..." }` | `200` | 严格限制 `/data/workspace/` 且禁止 `..`，违规返回 `400` |
| `PUT` | `/v1/vms/:id/files/raw` | 查询参数 `path`（限 `/data/workspace/`）；原始二进制体（上限 `64 MiB`） | `200` | 流式写入客机（免 JSON 膨胀），返回 `bytes`、`sha256`、`writtenPath` |
| `POST` | `/v1/vms/:id/files/bundle` | 可选 `dest`（默认 `/data/workspace`）；原始 `.tar.gz` 体（上限 `64 MiB`） | `200` | 上传 tarball 并直接解压到 `dest`，返回 `bytes`、`sha256` |
| `POST` | `/v1/vms/:id/files/fetch` | `{ "url": "https://...", "path": "/data/workspace/...", "sha256?" }` | `200` | 由 L2 服务端直接 `curl` 拉取（绕开弱 Nexus 中继），可选校验 `sha256` |
| `PUT` | `/v1/vms/:id/files/chunk` | 查询参数 `upload_id`, `index`；原始二进制体（上限 `32 MiB`） | `200` | 幂等写入 `/var/lib/boxd/uploads/<id>/<upload_id>/<index:06>.part` |
| `GET` | `/v1/vms/:id/files/uploads/:upload_id` | - | `200` | 查询已落盘分片列表 `parts: [{ index, bytes }]`、`totalBytes`，支持断点续传 |
| `POST` | `/v1/vms/:id/files/commit` | `{ "upload_id", "total_chunks", "dest_name" }` | `200` | 流式按序拼接至 `/var/lib/boxd/uploads/<id>/<dest_name>`，计算返回 `bytes`、`sha256`、`stagedPath` 并删除分片目录 |
| `GET` | `/v1/vms/:id/netcheck` | - | `200` | 一键诊断 L2 DNS、中科大 crates、`rustfs:9000`、GitHub、`CARGO_HOME`、swap 与 `/data` 剩余空间 |
| `GET` | `/v1/vms/:id/logs` | 查询参数 `limit`（默认 `50`） | `200` | `{ "logs": [ExecLogRecord] }`（每 VM SQLite 最多保留 200 条） |
| `GET` | `/v1/vms/:id/events` | 查询参数 `limit`（默认 `50`，上限 `500`） | `200` | 按 VM 持久化事件时间线（创建/启动/休眠/恢复/准入驱逐/租约更新与到期预警/启动对账/转后台任务） |
| `PUT` | `/v1/vms/:id/activity-leases/:task_id` | `{ "ttl_seconds": 3600 }` | `200` | 写入/续期保活租约，防止空闲回收器与内存准入器驱逐（到期时间在 `GET /v1/vms` 的 `lease_expires_at` 透出） |
| `GET` | `/v1/admin/storage/orphans` | 仅主令牌 | `200` | 扫描 `volumes/vms/*.img` 与 `mem-snapshots/*` 中无 DB 归属的孤儿文件 |
| `POST` | `/v1/admin/storage/gc` | 仅主令牌；体 `{ "dry_run": true }` | `200` | 清理孤儿卷与孤儿内存快照（默认 `dry_run: true`） |

### 2.4 秘钥与能力令牌（控制面）

| 方法 | 路径 | 请求体 | 成功状态 | 说明 |
| :--- | :--- | :--- | :---: | :--- |
| `POST` | `/v1/vms/:id/secrets` | `{ "name", "value" }` | `200` | 经 `AF_VSOCK` 直写 Guest `tmpfs /run/secrets/<name>`（`0600`），不落盘不打日志 |
| `POST` | `/v1/vms/:id/capabilities` | `{ "secret_name", "real_token", "allowed_hosts": [], "allowed_path_prefixes": [] }` | `201` | 将 `real_token` 仅存 L1 内存，返回临时 `capabilityToken`；`allowed_hosts` 默认 GitHub 常用域名 |
| `POST` | `/v1/cred-proxy/authorize` | `{ "capability_token", "target_host" }` | `200` / `401` / `403` | 供内部/调试校验能力令牌与目标域名 |

## 3. `boxd-cred-proxy` 数据面接口（`172.16.0.1:7421`，L2 可达）

| 方法 | 路径 | 请求头 | 说明 |
| :--- | :--- | :--- | :--- |
| `GET` | `/health` | - | 返回 `{ "status": "ok", "service": "boxd-cred-proxy" }` |
| `POST` | `/forward` | `X-Boxd-Capability`（必填）、`X-Boxd-Target-Url`（必填，必须 `https://`）、`X-Boxd-Method`（默认 `GET`） | 校验证书级令牌 + 域名白名单 + 路径前缀白名单（防 `..` 穿越）后，经 `curl --config -` stdin 注入 `Authorization: Bearer` 转发并返回上游状态码与响应体 |

状态码：`400` 非 `https://` 或非法 host；`401` 无效或已吊销令牌；`403` 域名或路径不在白名单；`502` 上游 curl 失败。

## 4. MCP JSON-RPC 工具参考（23 个，全量含 `inputSchema`）

端点：`POST /mcp`（无状态 Streamable HTTP；`GET /mcp` 返回 `405`）。支持方法：`initialize`、`tools/list`（返回完整 JSON Schema `inputSchema`）、`tools/call`。  
> **错误处理约定**：遵循 JSON-RPC 2.0，错误返回 HTTP `200` 且包含顶层 `"error": { "code", "message" }`（无 `"result"`），客户端请**优先判断 `error` 字段**。

| 工具名 | 必填参数 | 可选参数 | 行为 |
| :--- | :--- | :--- | :--- |
| `project_warmup` | `project_id` | - | 触发项目异步 Warmup 流水线并更新 `last_fingerprint` |
| `project_counter_next` | `project_id`, `name` | `prefix`, `min_value` | 原子分配项目递增编号（如 `R272`），防多会话撞号 |
| `sandbox_acquire` | - | `project_id`, `branch`, `name`, `vcpus`, `mem_mib`, `setup_cmd`, `owner`, `labels`, `repo`, `ref` | 创建或克隆预热快照/`repo@ref` 模板获得隔离 L2 |
| `sandbox_events` | `vm_id` | `limit` | 查询 VM 持久化生命周期事件时间线 |
| `sandbox_fork` | `vm_id` | `count`（默认 `1`） | CoW 磁盘冷启动 Fork |
| `sandbox_exec` | `vm_id`, `cmd` | `is_build`, `async`, `timeout_secs`, `detach` | **同步首选**（自动唤醒 `paused`/`stopped` VM） |
| `sandbox_exec_async` | `vm_id`, `cmd` | `is_build`, `timeout_secs` | **异步首选**：立即返回 `taskId`，后台运行长任务 |
| `sandbox_read_file` | `vm_id`, `path` | `offset`, `limit` | 分页读取 `/data/` 文件并附带 `totalBytes`/`truncated` |
| `sandbox_search` | `vm_id`, `pattern` | `path`, `max_results` | 在 `/data/` 下 `grep -rnI` 搜索（排除 `.git`/`target`/`node_modules`） |
| `sandbox_apply_patch` | `vm_id`, `path`, `target`, `replacement` | - | 经 hex JSON 精确替换文本（免 shell 引号问题） |
| `sandbox_task_status` | `task_id` | - | 查询异步任务状态、输出与截断标志 |
| `sandbox_task_cancel` | `task_id` | - | 取消异步任务并杀进程组防僵尸 |
| `sandbox_tasks_list` | - | `vm_id`, `status`, `limit` | 按条件列出异步任务 |
| `sandbox_task_purge` | - | `vm_id` | 清理已完成/已结束任务记录 |
| `sandbox_lease` | `vm_id` | `task_id`, `ttl_seconds`（默认 `3600`） | 创建或续期保活租约 |
| `sandbox_pin_ssh` | - | `vm_id` | 将 `2222` SSH 中继钉住到指定 VM（省略则解除） |
| `sandbox_snapshot` | `vm_id` | `name`（默认 `"snap"`） | 先 `sync`+`fsfreeze` 再创建 CoW 快照（`synced: true`） |
| `sandbox_rollback` | `vm_id` | `snapshot_name` | 原地回滚至指定或最新快照 |
| `sandbox_suspend` | `vm_id` | - | 休眠（优先 `zstd` 内存快照进入 `paused`） |
| `sandbox_resume` | `vm_id` | - | 恢复（热恢复后自动校准客机 UTC 时钟） |
| `sandbox_delete` | `vm_id`, `confirm` | - | 确认销毁沙箱并释放名称 |
| `project_fast_check` | `project_id`, `vm_id` | - | 强制 `cd <workdir>` 后执行 `[verify].lint_cmd` |
| `project_fast_test` | `project_id`, `vm_id` | - | 强制 `cd <workdir>` 后执行 `[verify].test_cmd` |

## 5. SSE 实时事件流

`GET /v1/events/stream`（需鉴权，每 15s 发送 `ping` 心跳）。每条 `data:` 为 JSON：`{ "kind", "ts", "data" }`。

主要 `kind`：`project_updated`、`warmup_accepted`、`warmup_started`、`warmup_step`、`warmup_completed`、`warmup_failed`、`vm_created`（若实现）、`vm_snapshot_created`、`vm_forked`、`vm_restored`、`vm_suspended`、`vm_resumed`、`vm_paused`、`vm_unpaused`、`vm_deleted`、`vm_exec`、`file_upload_committed`、`vm_idle_paused`、`vm_idle_stopped`、`vm_paused_downgraded`。

## 6. `.boxd/*.toml` 项目配方规范

完整示例见 [../.boxd/nexus-next.toml](../.boxd/nexus-next.toml)：

```toml
[project]
id = "my-repo"
repo_url = "https://github.com/org/my-repo"
default_branch = "main"
workdir = "/data/workspace"        # 强制固定为 /data/workspace

[runtime]
default_vcpus = 4
default_mem_mib = 2048
isolated_network_namespace = true

[fingerprint]
lockfiles = ["Cargo.lock"]

[cache]
sccache_namespace = "my-repo"
shared_artifact_paths = []

[[warmup.steps]]
name = "check"
cmd = "CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo check -j 2"

[verify]
lint_cmd = "cargo clippy --all-targets -- -D warnings"
test_cmd = "cargo test"
```

## 7. `boxd-server` 环境变量表

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `BOXD_API_TOKEN` | **必填** | 单一静态 Bearer / X-API-Key 鉴权令牌 |
| `BOXD_BIND_ADDR` | `127.0.0.1:7420` | 控制面监听地址（默认仅回环） |
| `BOXD_DATABASE_URL` | `sqlite:///var/lib/boxd/boxd.db?mode=rwc` | SQLite 数据库 URL |
| `BOXD_DATA_ROOT` | `/var/lib/boxd/storage` | CoW 存储根目录 |
| `BOXD_STORAGE_BACKEND` | `btrfs` | `btrfs` / `zfs` / `mock` |
| `BOXD_ZFS_POOL` | `boxdpool` | 仅 `zfs` 后端使用 |
| `BOXD_RUNTIME_MODE` | `mock` | `firecracker` 或 `mock` |
| `BOXD_FC_BIN` | `/usr/local/bin/firecracker` | Firecracker 可执行文件路径 |
| `BOXD_KERNEL_PATH` | `/var/lib/boxd/kernels/vmlinux-fc-x86_64` | L2 内核镜像路径 |
| `BOXD_ROOTFS_PATH` | `/var/lib/boxd/images/boxd-guest-rootfs.ext4` | L2 只读根镜像（L1 生产用 `dev-full-v1.ext4`） |
| `BOXD_RUNTIME_DIR` | `/run/boxd/vms` | 每 VM 运行时 `api.sock`/`vsock.sock`/`console.log` 目录 |
| `BOXD_L2_BRIDGE` | 无 | 设置为 `br-boxd-l2` 开启 per-VM TAP 与 L2 网络隔离 |
| `BOXD_L2_GW_IP` | `172.16.0.1` | L2 网桥网关 IP |
| `BOXD_TAP_POOL_SIZE` | `4` | 启动预创建的空闲 `bxpool*` TAP 数量 |
| `BOXD_MEM_SNAP_DIR` | `/var/lib/boxd/storage/mem-snapshots` | 同 VM `zstd` 内存快照存储目录（`0700`） |
| `BOXD_VOLUME_SIZE_GIB` | `4` | 新建稀疏 `/data` ext4 卷大小（1–64 GiB） |
| `BOXD_MAX_RUNNING_MEM_MIB` | 宿主机 `MemTotal - 1792` | 同时 `running` VM 的内存准入上限（`boxd-l1` 推荐 `6144`） |
| `BOXD_MAX_RUNNING_VMS` | `4` | 同时 `running` VM 数量上限（超限自动休眠无租约空闲 VM，否则 `503`） |
| `BOXD_CRED_PROXY_BIND` | 无 | 设置如 `172.16.0.1:7421` 启动宿主机凭证转发代理 |
| `BOXD_SSH_BIND_ADDR` | 无 | 设置如 `127.0.0.1:2222` 启动 `boxd-ssh` 监听 |
| `BOXD_SSH_MODE` | `gateway` | `gateway`（`russh 0.65` 用户名路由堡垒网关）或 `tcp`（旧版直通转发） |
| `BOXD_SSH_HOST_KEY` | `/var/lib/boxd/ssh_host_ed25519_key` | SSH 网关服务端 ed25519 主机私钥（首次启动自动生成） |
| `BOXD_SSH_GUEST_KEY` | `/var/lib/boxd/ssh_guest_ed25519_key` | SSH 网关连 L2 `sshd` 的内部 ed25519 私钥（需将 `.pub` 注入镜像 `/root/.ssh/authorized_keys`） |
| `BOXD_SSH_AUTHORIZED_KEYS` | `/home/boxd/.ssh/authorized_keys` | 客户端公钥白名单文件（热加载，无需重启） |
| `BOXD_SSH_TARGET` | 无 | 可选固定回退目标（仅兼容旧版 `root@host` 无运行中 VM 时使用） |
