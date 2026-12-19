# `boxd` 用户手册

> 面向开发者与 AI Coding Agent 的端到端使用指南。接口细节请查阅 [api-and-mcp-reference.md](./api-and-mcp-reference.md)，部署与故障排查请查阅 [operations-runbook.md](./operations-runbook.md)。

## 1. `boxd` 是什么

`boxd` 是运行在自有机器上的 **私有版 InstaBox + Rust 共享热编译沙箱平台**：

- **硬件级隔离**：L0 宿主机 → L1 隔离堡垒机（`boxd-l1`）→ L2 Firecracker MicroVM 沙箱池，每个任务独占一个轻量级虚拟机。
- **秒级启动与克隆**：冷启动约 `1.0s`（含 4 个预创建 TAP 池），CoW 快照/Fork 约 `16–26ms`，同 VM `zstd` 内存快照休眠 **`541ms`** / 热恢复 **`212ms`**。
- **共享只读、隔离写入**：项目依赖通过 `rustfs` S3 + `sccache 0.21.0` 共享给所有沙箱（`NO_CREDENTIALS` + `READ_ONLY`），沙箱无法反向投毒共享缓存；实测 `medivhc/nexus-next` 跨机命中率 **`100.00%`**。
- **凭据零泄露**：常规秘钥写入 Guest `tmpfs /run/secrets`（不落盘、不入快照）；GitHub 等 API 令牌通过 L1 `boxd-cred-proxy`（`172.16.0.1:7421`）代发并限制域名与路径前缀，真实 Token 永不进入 L2 内存。
- **多种接入方式**：嵌入式 Web 控制台（`/ui`）、REST API（`:7420`）、无状态 MCP（`/mcp`）、动态 SSH/SCP 中继（`:2222`），全链路可通过 Nexus 私有 P2P 网格访问。

## 2. 接入前准备

### 2.1 获取访问地址与鉴权 Token

`boxd-server` 在 `boxd-l1` 上仅绑定回环地址（安全边界），外部请通过 **SSH 端口转发** 或 **Nexus 服务** 接入：

| 入口 | 本地/L1 地址 | Nexus 服务名 | 说明 |
| :--- | :--- | :--- | :--- |
| 控制面 REST / MCP / UI | `http://127.0.0.1:7420` | `boxd-l1/boxd-api` (`http`) | 健康检查 `/v1/health` |
| 动态 SSH / SCP 中继 | `127.0.0.1:2222` | `boxd-l1/boxd-ssh` (`tcp`) | 自动转发至最新活跃 L2 的 `:22` |

鉴权采用单一静态 Bearer Token（`BOXD_API_TOKEN`），存放于 `boxd-l1` 的 `/etc/boxd/boxd.env`（权限 `0600`）。

```bash
# 示例 A：在 L0 通过 SSH 隧道转发控制面与 SSH 端口
ssh -L 7420:127.0.0.1:7420 -L 2222:127.0.0.1:2222 boxd@192.168.133.10

# 示例 B：导出环境变量（注意不要将真实 Token 写入 Git 仓库）
export BOXD_API_URL="http://127.0.0.1:7420"
export BOXD_API_TOKEN="<从 boxd-l1:/etc/boxd/boxd.env 获取>"

# 示例 C：通过 Nexus 检查服务可用性（在已入网设备上）
nexus ls boxd-l1
```

> **提示**：`/v1/health`、`/v1/stats` 与 `/ui` 页面本身无需鉴权（不包含任何敏感数据），其余所有 API 与 `/mcp` 均需携带 `Authorization: Bearer $BOXD_API_TOKEN` 或 `X-API-Key: $BOXD_API_TOKEN`。

## 3. 使用嵌入式 Web 控制台（`/ui`）

浏览器打开 `http://127.0.0.1:7420/ui`：

1. **顶部水位栏**（实时拉取 `/v1/stats`）：展示运行时模式（`firecracker`）、VM 数量（运行/暂停/停止）、活跃进程数、TAP 池余量（如 `4/4`）、内存快照磁盘占用（上限 `15 GiB`）、编译槽位余量（`2/2`）及存储后端（`BtrfsReflink`）。
2. **连接与新建**：输入 `BOXD_API_TOKEN` 后点击 **“连接并刷新”**，自动建立 SSE 事件流（`/v1/events/stream`）；填写 `project_id` 与可选名称后点击 **“+ 新建沙箱”**。
3. **项目配方与预热面板**：列出已注册项目（如 `medivhc-nexus-next`），点击 **“触发预热”** 后自动轮询 `GET /v1/operations/:id` 直到 `succeeded` / `failed`。
4. **沙箱操作与抽屉**：每台沙箱支持 **休眠**（优先同 VM `zstd` 内存快照进入 `paused`，超上限降级 `stopped`）、**唤醒**（优先内存热恢复，否则磁盘冷启）、**回滚**（原地回滚至最近 CoW 快照）、**Exec/日志**（打开右侧抽屉直接下发命令并查看历史日志）、**销毁**（二次确认，防止误删）。

## 4. 沙箱全生命周期（CLI / REST）

### 4.1 创建沙箱（支持幂等键）

```bash
curl -fsS -X POST "$BOXD_API_URL/v1/vms" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: req-demo-001" \
  -d '{
    "project_id": "medivhc-nexus-next",
    "name": "dev-01",
    "branch": "main",
    "vcpus": 4,
    "mem_mib": 2048
  }'
```

- 若 `project_id` 存在已完成的预热快照，控制面会通过 `btrfs reflink` 自动克隆该快照作为 `/data` 盘；否则创建全新的 `4 GiB` 稀疏 ext4 `/data` 盘（可通过 `BOXD_VOLUME_SIZE_GIB` 调整）。
- 重复发送相同的 `Idempotency-Key` 与相同请求体会直接回放原操作结果（`idempotentReplay: true`）；请求体不同则返回 `409 Conflict`。

### 4.2 执行命令与查看日志

```bash
# 执行普通命令（不占用编译槽位）
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/exec" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"cmd": "rustc --version; node -v; pnpm -v; df -h /data"}'

# 执行编译/测试命令（设置 is_build=true 自动受 BuildSemaphore 并发限流）
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/exec" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"cmd": "cd /data/workspace && cargo check -j 2", "is_build": true}'

# 查看最近 20 条执行日志（VM 删除后仍保留历史记录）
curl -fsS "$BOXD_API_URL/v1/vms/$VM_ID/logs?limit=20" \
  -H "Authorization: Bearer $BOXD_API_TOKEN"
```

### 4.3 快照、Fork 与原地回滚

```bash
# 创建命名磁盘 CoW 快照（约 16ms）
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/snapshots" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name": "before-refactor"}'

# Fork 出 2 台独立沙箱（自动执行 sync + fsfreeze + btrfs 快照 + 冷启动）
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/fork" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"count": 2}'

# 原地回滚到指定快照（省略 snapshot_name 则回滚至最新快照）
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/restore" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"snapshot_name": "before-refactor"}'
```

> **安全约束**：Fork 永远走纯磁盘 CoW 冷启动，**绝不复制**源 VM 的内存或 `/run/secrets` 临时秘钥。

### 4.4 休眠（`Paused` 内存快照）与热恢复

```bash
# 休眠：未达上限（<= 4 台且 <= 15 GiB）时生成同 VM zstd 压缩内存快照（约 541ms）
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/suspend" \
  -H "Authorization: Bearer $BOXD_API_TOKEN"

# 热恢复：直接从 mem.bin.zst 还原内存与进程状态（约 212ms）
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/resume" \
  -H "Authorization: Bearer $BOXD_API_TOKEN"
```

另有底层进程级暂停/继续接口：`POST /v1/vms/:id/pause` 与 `POST /v1/vms/:id/unpause`（直接调用 Firecracker `api.sock`，进程仍驻留内存）。

### 4.5 保活租约与安全销毁

- **保活租约**：长任务运行期间可写入租约，防止后台 60s 空闲回收器误休眠：
  ```bash
  curl -fsS -X PUT "$BOXD_API_URL/v1/vms/$VM_ID/activity-leases/ci-job-42" \
    -H "Authorization: Bearer $BOXD_API_TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"ttl_seconds": 3600}'
  ```
- **销毁沙箱**：必须通过 `X-Confirm-Delete` 请求头传入 VM 的 `id` 或 `name`，防止误操作：
  ```bash
  curl -fsS -X DELETE "$BOXD_API_URL/v1/vms/$VM_ID" \
    -H "Authorization: Bearer $BOXD_API_TOKEN" \
    -H "X-Confirm-Delete: $VM_ID"
  ```
  销毁时会自动终止 Firecracker 进程、清理 TAP 设备、删除内存快照、吊销该 VM 在 `cred-proxy` 上注册的所有能力令牌并移除 `/data` 盘文件（历史日志保留在 SQLite 中）。

## 5. SSH 与 SCP 登录沙箱

`dev-full-v1.ext4` 已内置 `OpenSSH_9.6p1`（禁用密码登录，仅公钥）。

```bash
# 1. 查询当前沙箱 SSH 连接信息
curl -fsS "$BOXD_API_URL/v1/vms/$VM_ID/ssh" \
  -H "Authorization: Bearer $BOXD_API_TOKEN"

# 2. 通过 L1 ProxyJump 登录最新活跃 L2
ssh -J boxd@192.168.133.10 -p 2222 root@127.0.0.1

# 3. 上传代码或产物（实测 28.9–37.4 MB/s）
scp -o ProxyJump=boxd@192.168.133.10 -P 2222 ./project.tar.gz root@127.0.0.1:/data/workspace/
```

> **提示**：当存在多台运行中的 L2 时，`127.0.0.1:2222` 动态转发到 `guest_cid` 最大（即最新启动）的那台 L2。

## 6. 上传文件到沙箱

### 6.1 小文件直传（仅限 `/data/workspace/`）

```bash
curl -fsS -X PUT "$BOXD_API_URL/v1/vms/$VM_ID/files" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"path": "/data/workspace/hello.txt", "content": "hello boxd\n"}'
```

尝试写入 `/data/workspace/` 之外或包含 `..` 会被拦截并返回 `400 Bad Request`。

### 6.2 大文件分片上传（流式落盘 + SHA-256 校验）

适合 ≥ 64 MiB 的文件（避免经 `vsock` 传输造成阻塞）：

```bash
curl -fsS -X PUT "$BOXD_API_URL/v1/vms/$VM_ID/files/chunk?upload_id=u1&index=0" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" --data-binary @part0.bin
curl -fsS -X PUT "$BOXD_API_URL/v1/vms/$VM_ID/files/chunk?upload_id=u1&index=1" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" --data-binary @part1.bin

curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/files/commit" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"upload_id": "u1", "total_chunks": 2, "dest_name": "bundle.tar.gz"}'
```

服务端会流式合并分片至 `/var/lib/boxd/uploads/<vm_id>/<dest_name>`，返回 `bytes` 与 `sha256` 并自动清理临时分片目录。

## 7. 项目配方与 `sccache` 共享热编译

### 7.1 注册项目配方（`.boxd/*.toml`）

参考仓库内的 [.boxd/nexus-next.toml](../.boxd/nexus-next.toml)，通过 `POST /v1/projects` 注册：

```bash
python3 -c 'import json; print(json.dumps({"spec_toml": open(".boxd/nexus-next.toml").read()}))' \
  | curl -fsS -X POST "$BOXD_API_URL/v1/projects" \
      -H "Authorization: Bearer $BOXD_API_TOKEN" \
      -H "Content-Type: application/json" -d @-
```

> **规则**：`[project].workdir` 必须固定为 `/data/workspace`（确保跨机器 `sccache` 命中率一致）。

### 7.2 触发异步预热

```bash
OP_ID=$(curl -fsS -X POST "$BOXD_API_URL/v1/projects/medivhc-nexus-next/warmup" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" | python3 -c 'import sys,json; print(json.load(sys.stdin)["operationId"])')

# 轮询状态（accepted -> running -> succeeded / failed）
curl -fsS "$BOXD_API_URL/v1/operations/$OP_ID" -H "Authorization: Bearer $BOXD_API_TOKEN"
```

### 7.3 在 L2 中使用 `sccache` 只读缓存（默认防投毒）

`dev-full-v1.ext4` 已默认导出 `SCCACHE_S3_NO_CREDENTIALS=true` 与 `SCCACHE_S3_RW_MODE=READ_ONLY`：

- **普通开发/Agent 沙箱（RO）**：直接运行 `cargo check` / `cargo test` 即可读取 `http://172.16.0.1:9000/boxd-sccache`；若尝试写入或投毒会被 `rustfs` 返回 `HTTP 403`。
- **只读 rootfs 提示**：由于根文件系统 `/` 为只读，运行 Cargo 前请将可写缓存目录指到 `/data/cargo`（并保留 `RUSTUP_HOME=/opt/rustup`、`PATH="/opt/cargo/bin:$PATH"`），配置中科大 sparse 索引：
  ```toml
  # /data/cargo/config.toml
  [source.crates-io]
  replace-with = "ustc"
  [source.ustc]
  registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"
  ```
- **Warmup 写入注意事项**：在预热环境注入 RW AWS 凭据前，必须先执行 `unset SCCACHE_S3_NO_CREDENTIALS`（`boxd-api` 的异步 `warmup` 流水线已自动执行该操作）。

## 8. 凭据安全注入（`tmpfs` vs `cred-proxy`）

### 方式 A：推荐 — L1 宿主机凭证代理（真实 Token 不进 L2 内存）

1. 在宿主机侧为某个 VM 注册受限能力令牌（限定域名 + 路径前缀）：
   ```bash
   curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/capabilities" \
     -H "Authorization: Bearer $BOXD_API_TOKEN" \
     -H "Content-Type: application/json" \
     -d '{
       "secret_name": "GH_PAT",
       "real_token": "github_pat_xxx",
       "allowed_hosts": ["api.github.com"],
       "allowed_path_prefixes": ["/repos/medivhc/nexus-next"]
     }'
   # 返回 ephemeral capabilityToken（例如 cap_vm-xxx_...），不回显 real_token
   ```
2. 在 L2 沙箱内通过 `172.16.0.1:7421/forward` 发起 HTTPS 请求：
   ```bash
   curl -sS -X POST http://172.16.0.1:7421/forward \
     -H "X-Boxd-Capability: $CAP_TOKEN" \
     -H "X-Boxd-Target-Url: https://api.github.com/repos/medivhc/nexus-next"
   ```
   - 非白名单域名或非白名单路径（含 `..` 穿越）返回 `403`；非 `https://` 返回 `400`；VM 删除后能力令牌自动吊销并返回 `401`。

### 方式 B：直注 Guest `tmpfs /run/secrets`（用于进程直读场景）

```bash
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/secrets" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name": "MY_TOKEN", "value": "secret-value"}'
```

经 `AF_VSOCK` 直接写入内存文件系统 `/run/secrets/MY_TOKEN`（权限 `0600`），不写入 SQLite、不打日志、不随磁盘快照克隆。

## 9. AI Coding Agent 接入 MCP

`boxd` 提供无状态 Streamable HTTP JSON-RPC 端点 `POST /mcp`（`GET /mcp` 返回 `405 Method Not Allowed`），已接通全部 **11 个工具**（完整参数见 [api-and-mcp-reference.md](./api-and-mcp-reference.md#4-mcp-json-rpc-工具参考11-个)）。

```bash
# 列出工具
curl -fsS -X POST "$BOXD_API_URL/mcp" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'

# 示例：获取沙箱 -> 执行项目快速检查
curl -fsS -X POST "$BOXD_API_URL/mcp" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "jsonrpc": "2.0",
    "id": 2,
    "method": "tools/call",
    "params": {
      "name": "project_fast_check",
      "arguments": { "project_id": "medivhc-nexus-next", "vm_id": "vm-xxxxxxxxxx" }
    }
  }'
```

典型 Agent 工作流：
1. `sandbox_acquire`（获取已预热克隆的独立沙箱）
2. `sandbox_exec`（编辑/验证）或 `sandbox_fork`（并行探索多条修复方案）
3. `project_fast_check` / `project_fast_test`（自动占用 `BuildSemaphore` 防止打爆 CPU/内存）
4. `sandbox_snapshot` → 失败时 `sandbox_rollback`
5. 任务结束调用 `sandbox_delete`（传入 `confirm = vm_id 或 name`）

## 10. 常见问题（FAQ）

| 问题 | 原因与处理 |
| :--- | :--- |
| L2 内无法解析域名（如 `mirrors.ustc.edu.cn`） | 检查 L2 `/etc/resolv.conf` 是否被覆盖为 `127.0.0.53`；应为 `223.5.5.5` / `119.29.29.29`（详见 [operations-runbook.md](./operations-runbook.md#6-常见故障排查)）。 |
| `cargo` 报错 `Read-only file system`（写入 `/root/.rustup` 或 `/opt/cargo`） | `dev-full-v1.ext4` 以只读挂载。设置 `RUSTUP_HOME=/opt/rustup`、`CARGO_HOME=/data/cargo`、`PATH="/opt/cargo/bin:$PATH"`。 |
| `sccache` 报错拒绝使用 RW 凭据 | `dev-full-v1.ext4` 默认导出 `SCCACHE_S3_NO_CREDENTIALS=true`；写入模式必须先 `unset SCCACHE_S3_NO_CREDENTIALS`。 |
| `POST /v1/vms` 使用已删 VM 同名返回 `500` | 当前 SQLite `vms.name` 为 `UNIQUE` 且删除采用软状态 `deleted`。请使用新名称或带时间戳后缀。 |
| L2 访问 `172.16.0.1:7420` 或 `172.16.0.1:22` 超时 | 这是**预期安全隔离行为**；控制面与 L1 SSH 仅对回环/受控管理端开放。 |
| L2 内 `PUT` 到 `rustfs:9000/boxd-sccache/...` 返回 `403` | 这是**预期防投毒行为**；普通 L2 仅有 `s3:ListBucket` 与 `s3:GetObject` 只读权限。 |
| `DELETE /v1/vms/:id` 返回 `409 Conflict` | 缺少或错误设置 `X-Confirm-Delete` 头，需等于 VM 的 `id` 或 `name`。 |
