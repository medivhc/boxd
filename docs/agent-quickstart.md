# Agent 独立接入指南：加入 Nexus 并使用 `boxd` 进行开发

> **自包含文档**：AI Coding Agent 仅需阅读本文件，即可从零完成 **Nexus 入网（v0.6.11）→ 连接 `boxd-l1` → 获取 Firecracker L2 沙箱 → 编译/测试/调试 → 安全回收** 的全流程。  
> **安全红线**：本文档不包含任何真实 Token、PAT 或加入码；涉及秘密时必须向用户索取并在运行时通过环境变量传入，禁止打印、写入仓库或提交到 Git。

---

## 0. 你需要向用户确认的输入（仅 2 项）

| 输入项 | 说明 | 什么时候需要 |
| :--- | :--- | :--- |
| **入网方式** | A. 让用户/管理员在管理设备 `anchor` 上批准你的 **`nxj2-` 长加入码**（新设备推荐）；或 B. 用户直接给你一个 `nxa1-...` Agent 凭据 | 第 1–2 步 |
| **`BOXD_API_TOKEN`** | `boxd-server` 的单一静态 Bearer Token（存放于 `boxd-l1:/etc/boxd/boxd.env`，权限 `0600`） | 第 4 步起 |

---

## 1. 现网关键参数（固定不变）

| 角色 | 值 |
| :--- | :--- |
| **Nexus 版本** | `v0.6.11` |
| **中继（relay）** | `https://signal.bewith.link` |
| **碰头（rendezvous）** | `https://signal.bewith.link/pkarr`、`http://124.221.50.187:3341/pkarr` |
| **管理设备（审批方）** | `anchor`（racknerd） |
| **目标 `boxd` 宿主机节点名** | **`boxd-l1`**（节点 ID `a7c0c745`） |
| **已发布服务 1（控制面/MCP/UI）** | **`boxd-l1/boxd-api`**（`http`，自动注入 `BOXD_API_URL=http://{addr}`，健康检查 `/v1/health`） |
| **已发布服务 2（SSH 用户名路由网关）** | **`boxd-l1/boxd-ssh`**（`tcp`，内置 `russh` 堡垒网关，支持 `<vm_id>@host`、`<name>@host`、`root+<vm>@host`、`root@host` 及 `paused`/`stopped` 透明唤醒） |

---

## 2. 安装并加入 Nexus 网络（v0.6.11）

### 2.1 下载 `nexus`（优先国内镜像）

```bash
# 国内网络推荐（如不可达可改用 GitHub Release：medivhc/nexus-next v0.6.11）
curl -fsSLO https://bewith.link/dl/nexus-0.6.11-linux-x86_64.tar.gz
tar xzf nexus-0.6.11-linux-x86_64.tar.gz
sudo install -m 0755 nexus-0.6.11-linux-x86_64/nexus /usr/local/bin/nexus
nexus --version   # 期望输出: nexus 0.6.11
```

（若为 arm64 或其他平台，请从 `https://github.com/medivhc/nexus-next/releases/tag/v0.6.11` 下载对应包并校验 `SHA256SUMS`。）

### 2.2 启动常驻 daemon

- **情况 A：普通网络（能直连公网）**
  ```bash
  # 长期运行推荐用 daemon install（交给 systemd/系统服务托管）；无 systemd 时直接后台运行 nexus daemon
  nexus daemon install \
    --name <你的唯一设备名> \
    --transit-udp off \
    --relay https://signal.bewith.link \
    --rendezvous https://signal.bewith.link/pkarr \
    --rendezvous http://124.221.50.187:3341/pkarr
  ```
- **情况 B：受限网络 / 容器 / 只能走 HTTP 代理且禁用 UDP**
  ```bash
  NEXUS_LOCAL_CONTROL_TCP=1 NEXUS_RELAY_PROXY_FROM_ENV=1 nohup nexus daemon \
    --name <你的唯一设备名> --relay-only --transit-udp off \
    --relay https://signal.bewith.link \
    --rendezvous https://signal.bewith.link/pkarr \
    --rendezvous http://124.221.50.187:3341/pkarr \
    > /tmp/nexus-daemon.log 2>&1 &
  ```
  > 提示：身份保存在 `~/.local/share/nexus`（或 `--data-dir` 指定目录）。**重启无需重新批准**；数据目录丢失则视为新设备。

### 2.3 生成长加入码并请求批准（一律用 `nxj2-` 长码！）

```bash
nexus join
```

输出会包含两个码（**10 分钟内有效**）：
- 短码（如 `7KQ4M-9XZ21`）：依赖碰头服务，经常 `not_found`，**不要用**。
- **长加入码（`nxj2-` 开头）**：不依赖碰头服务，**把这个完整字符串交给用户/管理员**，批准前保持 daemon 在线。

管理员在 `anchor` 上执行的批准命令（你可以直接发给用户）：
```bash
nexus --data-dir /var/lib/nexus-anchor5 device approve <nxj2-长加入码> --name <你的设备名>
```

> 若用户直接提供了 `nxa1-` 开头的 Agent 凭据，只需在后续 `nexus` 命令上设置环境变量 `export NEXUS_AGENT="nxa1-..."`（或传 `--agent`），即可受控调用被授权服务。

### 2.4 验证入网与 `boxd-l1` 服务可用

```bash
nexus relay ls        # 确认至少有一条中继显示“当前活跃”
nexus ls              # 确认可以看到 boxd-l1（在线，0.6.11）
nexus ls boxd-l1      # 确认可见 boxd-l1/boxd-api (http) 和 boxd-l1/boxd-ssh (tcp)
```

---

## 3. 将 `boxd` 服务映射到本机

打开两个后台端口转发（或者直接用 `nexus run --use boxd-l1/boxd-api -- <cmd>` 临时运行单条命令）：

```bash
# 映射控制面 / REST / MCP / Web UI 到本机 127.0.0.1:7420
nohup nexus connect boxd-l1/boxd-api --listen 127.0.0.1:7420 > /tmp/nx-boxd-api.log 2>&1 &

# 映射动态 SSH / SCP 中继到本机 127.0.0.1:2222
nohup nexus connect boxd-l1/boxd-ssh --listen 127.0.0.1:2222 > /tmp/nx-boxd-ssh.log 2>&1 &

# 等待监听就绪并校验健康状态（无需 Token）
sleep 1
curl -fsS http://127.0.0.1:7420/v1/health; echo
curl -fsS http://127.0.0.1:7420/v1/stats; echo
```

期望 `/v1/health` 返回：
```json
{"active_microvms":0,"build_slots_available":2,"build_slots_capacity":2,"runtime_mode":"firecracker","status":"ok","storage_backend":"BtrfsReflink"}
```

然后导入用户提供的 `BOXD_API_TOKEN`（鉴权同时支持 `Authorization: Bearer` 与 `X-API-Key`）：

```bash
export BOXD_API_URL="http://127.0.0.1:7420"
export BOXD_API_TOKEN="<由用户提供>"
```

> 若使用 **自愈隧道守卫脚本**（推荐替代手写 `nohup nexus connect ... &`，内置指数退避重连 + `/v1/health` 巡检 + 只杀自身子进程）：
> ```bash
> ./scripts/boxd-connect.sh   # 可选 --api-port 17420 --ssh-port 12222 --no-ssh
> ```
> 若使用 `nexus run` 自动注入 URL（配合 Vault 免明文令牌，推荐）：
> ```bash
> # 管理员先在 anchor 上将 BOXD_API_TOKEN 写入 Vault（条目名 boxd-api-token）：
> #   ./scripts/anchor-setup-boxd-acl.sh --device <你的设备名> --token-from-ssh boxd@192.168.133.10
> # 本机同步一次后即可零明文运行：
> nexus vault sync
> ./scripts/boxd-vault-run.sh -- sh -c 'curl -fsS "$BOXD_API_URL/v1/health"'
> ```
> 若仅需注入 URL（手动管理令牌）：
> ```bash
> nexus run --use boxd-l1/boxd-api -- sh -c 'curl -fsS "$BOXD_API_URL/v1/health"'
> ```

---

## 4. 使用 `boxd` 进行开发的标准流程

### 4.1 环境特征（必读，避免踩坑）

每个 L2 沙箱是独立 Firecracker MicroVM，基于只读根镜像 `dev-full-v1.ext4`（`2.4G`）+ 可写稀疏 ext4 盘 `/data`（默认 **`4 GiB`**）+ 内存盘 `/tmp`（`512 MiB tmpfs`）+ `/run/secrets`（`tmpfs`, `0600`）：

- **已预装工具与默认调优（v2.2 开箱可用）**：`rustc 1.100.1` + `cargo` + `clippy` + `rustfmt` + `wasm32-unknown-unknown`、`clang 18.1.3`、`mold 2.30.0`、`sccache 0.21.0`、`git 2.43.0`、`python 3.12.3`、`Node v18.19.1`、`pnpm 12.30.1`、`OpenSSH_9.6p1`（仅公钥登录）。镜像已自动默认配置：
  - **`CARGO_HOME=/data/cargo`**（可写，不再是只读 `/opt/cargo`）且启动自动生成 `/data/cargo/config.toml`（中科大 sparse + `clang` + `mold`）。
  - **`CARGO_BUILD_JOBS=min(nproc, mem_gib)`**（2G 机默认 `2`，4G 机默认 `4`）、**`CARGO_INCREMENTAL=0`**、**`CARGO_PROFILE_DEV_DEBUG=0`**、**`CARGO_PROFILE_TEST_DEBUG=0`**。
  - **自动 `4 GiB` Swap**：当内存 `<= 4.5 GiB` 且 `/data` 可用 `>= 10 GiB` 时自动创建并启用 `/data/.boxd-swapfile`，避免 `rustc` 链接阶段 OOM `signal 9`。
  - **当前默认 `/data` 稀疏盘**：`24 GiB`（`BOXD_VOLUME_SIZE_GIB=24`）。
- **根文件系统 `/` 是只读的**：所有代码与构建产物请放在 `/data/workspace` 下。
- **可用 MCP 工具（26/26 已接通，均含完整 JSON Schema `inputSchema`）**：`sandbox_exec` 主打同步（`inputSchema` 已声明 `detach_on_timeout: true`，超时不杀自动转后台 `taskId`），`sandbox_exec_async` 为长任务首选；已含 `sandbox_events`、`project_counter_next`、`sandbox_costs`、`cache_namespace_grant`、`cache_evict`，以及 `sandbox_read_file`、`sandbox_search`、`sandbox_apply_patch`、`sandbox_tasks_list`、`sandbox_task_purge`、`sandbox_pin_ssh`。
- **v2.7 预装 UI 自动化与调试工具**：`dev-full-v1.ext4` 已升级 **`Node v22.20.0`** 并预置 **`playwright-core` + `chrome-headless-shell`**（`/opt/playwright` & `/opt/pw-browsers`，已导出 `NODE_PATH`、`PLAYWRIGHT_BROWSERS_PATH`、`PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH`），以及 **`tcpdump`、`iproute2`（`ip`/`ss`）、`strace`**、`/etc/gitconfig` 与默认 `SCCACHE_S3_KEY_PREFIX`。
- **独立 `boxd` CLI（`crates/boxd-cli`）**：可直接使用 `boxd connect`（自愈隧道守卫）、`boxd ssh <vm>`（用户名路由）、`boxd exec <vm> <cmd> --detach-on-timeout --timeout 30`、`boxd logs <task_id> --follow`、`boxd events <vm>`、`boxd netcheck <vm>`、`boxd template ls|warmup <repo> [ref]`、`boxd token create|ls|revoke` 与 `boxd counter next <project> <name>`。
- **v2.2 可靠性保证**：`exec` 自动刷新活跃度并对 `paused`/`stopped` VM 透明唤醒；内存快照恢复自动校准 UTC 时钟（`clockSynced: true`）；磁盘快照自动执行 `sync` + `fsfreeze`（`synced: true`，回滚不丢文件）；SQLite 已开启 WAL 模式；**注意**：MCP 错误以标准 JSON-RPC `{ "error": { "code", "message" } }` 返回（HTTP `200`），客户端务必先检查 `resp.get("error")` 再读取 `resp.get("result")`。
- **`sccache 0.21.0` 共享缓存说明**：本项目已验证使用 **`SCCACHE_S3_KEY_PREFIX=medivhc-nexus-next/`** 可命中 `rustfs:9000/boxd-sccache` 中预热的 87+ 对象；普通沙箱为 `SCCACHE_S3_RW_MODE=READ_ONLY`（防投毒，禁止写入）。

### 4.2 创建沙箱（REST）

```bash
VM_NAME="agent-dev-$(date +%s)"
VM_ID=$(curl -fsS -X POST "$BOXD_API_URL/v1/vms" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: acq-$VM_NAME" \
  -d "{\"project_id\":\"medivhc-nexus-next\",\"name\":\"$VM_NAME\",\"vcpus\":4,\"mem_mib\":2048}" \
  | python3 -c 'import sys,json; print(json.load(sys.stdin)["vmId"])')
echo "VM_ID=$VM_ID"
```

- 如果该 `project_id` 已有预热快照，会自动通过 `btrfs reflink` 瞬时克隆；否则创建全新 `4 GiB` 稀疏 `/data` 盘。
- 当前已注册项目可通过 `curl -fsS "$BOXD_API_URL/v1/projects" -H "Authorization: Bearer $BOXD_API_TOKEN"` 查看（默认含 `medivhc-nexus-next`）。
- 也可以在 `boxd-l1` 上同时打开 `http://127.0.0.1:7420/ui` 可视化查看状态水位、TAP 池与日志。

### 4.3 把代码放进沙箱（3 种方式）

1. **小文件直传 REST（仅限 `/data/workspace/`，禁止 `..`）**：
   ```bash
   curl -fsS -X PUT "$BOXD_API_URL/v1/vms/$VM_ID/files" \
     -H "Authorization: Bearer $BOXD_API_TOKEN" \
     -H "Content-Type: application/json" \
     -d '{"path":"/data/workspace/hello.txt","content":"hello boxd\n"}'
   ```
2. **SSH/SCP 用户名路由直传（推荐，内置 `russh` 堡垒网关，多机并行不串台！）**：
   ```bash
   tar --exclude=.git --exclude=target -czf /tmp/src.tar.gz -C <你的仓库目录> .
   # 支持 <vm_id>@127.0.0.1、<vm_name>@127.0.0.1、root+<vm>@127.0.0.1（以及兼容旧版的 root@127.0.0.1）
   ssh -p 2222 "${VM_ID}@127.0.0.1" 'mkdir -p /data/workspace/src'
   scp -P 2222 /tmp/src.tar.gz "${VM_ID}@127.0.0.1:/data/workspace/src.tar.gz"
   ```
   > - 目标 VM 若处于 `paused` 或 `stopped`，SSH 连接时会自动**透明唤醒**并直连其 L2 `sshd`。
   > - 支持交互式 PTY、`exec`、退出码透传以及 OpenSSH 9+ `scp`（`sftp` 子系统）。
   > - 仅校验 `/home/boxd/.ssh/authorized_keys`（或 `BOXD_SSH_AUTHORIZED_KEYS`）中的授权公钥，未知 VM 或未授权公钥直接拒绝。
   > - `GET /v1/vms/$VM_ID/ssh` 会返回 `"routing": "username"`、`"user": "$VM_ID"` 与 `"command": "ssh -p 2222 $VM_ID@127.0.0.1"`。
3. **大文件传输 / 断点续传 / 服务端直拉（v2.5，绕开弱中继）**：
   ```bash
   # 方式 3A：原始二进制流上传（免 JSON +33% 膨胀，上限 64 MiB）
   curl -fsS -X PUT "$BOXD_API_URL/v1/vms/$VM_ID/files/raw?path=/data/workspace/app.patch" \
     -H "Authorization: Bearer $BOXD_API_TOKEN" --data-binary @app.patch

   # 方式 3B：直接上传 tar.gz 并解压至 /data/workspace
   curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/files/bundle?dest=/data/workspace/src" \
     -H "Authorization: Bearer $BOXD_API_TOKEN" --data-binary @src.tar.gz

   # 方式 3C：L2 服务端直拉 URL（可选 sha256 校验，彻底绕开 Nexus 中继传大包）
   curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/files/fetch" \
     -H "Authorization: Bearer $BOXD_API_TOKEN" -H "Content-Type: application/json" \
     -d '{"url":"https://example.com/src.tar.gz","path":"/data/workspace/src.tar.gz"}'

   # 方式 3D：分片上传 + 断点续传查询（传 dest_path 可自动搬运入 Guest；extract=true 时 dest_path 即解压目标目录名本身，不会自动去掉 .tar.gz 后缀）
   curl -fsS -X PUT "$BOXD_API_URL/v1/vms/$VM_ID/files/chunk?upload_id=u1&index=0" \
     -H "Authorization: Bearer $BOXD_API_TOKEN" --data-binary @part0.bin
   curl -fsS "$BOXD_API_URL/v1/vms/$VM_ID/files/uploads/u1" -H "Authorization: Bearer $BOXD_API_TOKEN"
   curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/files/commit" \
     -H "Authorization: Bearer $BOXD_API_TOKEN" -H "Content-Type: application/json" \
     -d '{"upload_id":"u1","total_chunks":1,"dest_name":"bundle.tar.gz","dest_path":"/data/workspace/src","extract":true}'
   ```

### 4.4 执行命令、异步长任务与 Rust 极速编译（`sccache` 只读共享缓存）

> **长构建（> 300s）必用 `async: true`**（或 MCP `sandbox_exec_async`）：立即返回 `202` + `taskId`，后台脱离 HTTP 生命周期运行并持久化到 SQLite，即使中继断开也不会丢失状态；支持 `POST /v1/tasks/:task_id/cancel` 杀进程组防僵尸进程。

```bash
# 方式 A：同步短命令（建议带 timeout_secs；超时自动 killpg 并返回 504 + 记录日志）
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/exec" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"cmd": "rustc --version; df -h /data", "timeout_secs": 60}'

# 方式 B：异步长任务（推荐用于 cargo check/build/test）
TASK_ID=$(curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/exec" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "async": true,
    "is_build": true,
    "timeout_secs": 900,
    "cmd": "set -e; export RUSTUP_HOME=/opt/rustup CARGO_HOME=/data/cargo PATH=\"/opt/cargo/bin:$PATH\" RUSTC_WRAPPER=/usr/local/bin/sccache SCCACHE_BUCKET=boxd-sccache SCCACHE_ENDPOINT=http://172.16.0.1:9000 SCCACHE_REGION=us-east-1 SCCACHE_S3_KEY_PREFIX=medivhc-nexus-next/ SCCACHE_S3_NO_CREDENTIALS=true SCCACHE_S3_READ_ONLY=true SCCACHE_S3_USE_SSL=false; mkdir -p /data/cargo; printf \"[source.crates-io]\nreplace-with = \\\"ustc\\\"\n[source.ustc]\nregistry = \\\"sparse+https://mirrors.ustc.edu.cn/crates.io-index/\\\"\n\" > /data/cargo/config.toml; cd /data/workspace/src && CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/data/workspace/target cargo check -j 2 && sccache --show-stats"
  }' | python3 -c 'import sys,json; print(json.load(sys.stdin)["taskId"])')

# 轮询任务结果（status: queued | running | succeeded | failed | timed_out | cancelled）
curl -fsS "$BOXD_API_URL/v1/tasks/$TASK_ID" -H "Authorization: Bearer $BOXD_API_TOKEN"

# 增量读取运行中日志（运行中实时读 /tmp/boxd-logs/<task_id>.{out,err}；支持 Idempotency-Key 去重起任务）
curl -fsS "$BOXD_API_URL/v1/tasks/$TASK_ID/log?offset=0&limit=65536&stream=stdout" -H "Authorization: Bearer $BOXD_API_TOKEN"

# 一键网络诊断（DNS / USTC crates / rustfs / GitHub / swap / 磁盘）
curl -fsS "$BOXD_API_URL/v1/vms/$VM_ID/netcheck" -H "Authorization: Bearer $BOXD_API_TOKEN"

# 如需取消（会向沙箱内整个进程组发 SIGTERM -> SIGKILL，避免僵尸进程）
# curl -fsS -X POST "$BOXD_API_URL/v1/tasks/$TASK_ID/cancel" -H "Authorization: Bearer $BOXD_API_TOKEN"
```

实测基准（`medivhc/nexus-next` 子 crate）：独立无凭据 RO L2 **`87/87`（`100.00%`）命中**，均值读取 **`0.003s`**，`0` 错误。

> **中继抖动建议**：远端经 Nexus 中继访问时，客户端对幂等 `GET`/`POST (Idempotency-Key)`/MCP 调用建议加 2–3 次指数退避重试（`1s / 2s / 4s`），并优先使用 MCP 通道完成全生命周期操作。

### 4.5 快照、Fork、回滚、休眠恢复与保活租约

| 操作 | 调用 | 说明 |
| :--- | :--- | :--- |
| 磁盘快照 | `POST /v1/vms/$VM_ID/snapshots` `{"name":"ckpt1"}` | `btrfs reflink`，约 `16 ms` |
| 并行 Fork | `POST /v1/vms/$VM_ID/fork` `{"count":2}` | 自动 `sync` + `fsfreeze` + 纯磁盘 CoW 冷启（不复制内存/秘钥） |
| 原地回滚 | `POST /v1/vms/$VM_ID/restore` `{"snapshot_name":"ckpt1"}` | 停机回滚磁盘并重启 |
| 内存快照休眠 | `POST /v1/vms/$VM_ID/suspend` | 同 VM `zstd` 压缩快照进入 `paused`（约 `541 ms`，限 `4` 台 / `15 GiB`） |
| 热恢复 | `POST /v1/vms/$VM_ID/resume` | 从内存快照还原进程与 `/tmp`（约 `212 ms`） |
| 保活租约 | `PUT /v1/vms/$VM_ID/activity-leases/<task_id>` `{"ttl_seconds":3600}` | 防止后台 60s 巡检器在空闲 30m 后休眠 |
| 查看日志 | `GET /v1/vms/$VM_ID/logs?limit=20` | VM 删除后仍可读取最近 200 条记录 |

### 4.6 多会话共享宿主机隔离约定（v2.4 必读）

当多个 Agent 会话在同一台云主机/开发机上并行使用 `boxd` 时，请同时做好 **服务端硬隔离（v2.4）** 与 **客户端约定**：

1. **优先使用 `nexus run` 动态端口，避免抢占 `7420`/`2222`**：
   ```bash
   # 每个会话自动获配独立临时本地端口，退出自动释放；SSH 走用户名路由 <vm_id>@127.0.0.1
   nexus run --use boxd-l1/boxd-api -- sh -c 'curl -fsS -H "Authorization: Bearer $BOXD_API_TOKEN" "$BOXD_API_URL/v1/health"'
   ```
2. **使用 `owner` 归属标签或受限子令牌 `bxd_...` 防止误删/越权**：
   - **轻量防误操作（主令牌 + `X-Boxd-Owner`）**：建机时传 `"owner": "<会话ID>"`（或头 `X-Boxd-Owner: <会话ID>`），后续 `GET /v1/vms?owner=<会话ID>` 仅看自己；若带不同 `X-Boxd-Owner` 误碰他人 VM，控制面返回 **`409 Conflict`**（显式 `X-Override-Owner: 1` 才可接管）。
   - **权限级隔离（管理员预签发子令牌 `bxd_...`）**：
     ```bash
     # 由管理员用主令牌签发，明文仅返回一次，库内仅存 SHA-256
     curl -fsS -X POST "$BOXD_API_URL/v1/tokens" \
       -H "Authorization: Bearer $BOXD_API_TOKEN" -H "Content-Type: application/json" \
       -d '{"label":"sess-a","owner":"sess-a","project_id":"medivhc-nexus-next","ttl_secs":86400}'
     # 回收时立即吊销（后续请求 401）：
     curl -fsS -X DELETE "$BOXD_API_URL/v1/tokens/<tok_id>" -H "Authorization: Bearer $BOXD_API_TOKEN"
     ```
     子令牌只能看到并操作自己的 VM（越权一律 `403`，忽略 `X-Override-Owner`），不能签发新令牌或修改全局 SSH Pin。
3. **并行任务编号使用原子计数器，避免撞号（如 `R271` 冲突）**：
   ```bash
   # min_value 可传入当前 GitHub main 最大号 + 1 作为初始下限；返回 {"value":272,"formatted":"R272"}
   curl -fsS -X POST "$BOXD_API_URL/v1/projects/medivhc-nexus-next/counters/R/next" \
     -H "Authorization: Bearer $BOXD_API_TOKEN" -H "Content-Type: application/json" \
     -d '{"prefix":"R","min_value":272}'
   ```
   （MCP 等价工具：`project_counter_next`。）
4. **客户端云主机本地卫生**：各会话使用独立仓库克隆或 `git worktree`；禁止广谱 `pkill -f nexus`（避免误杀共享 `nexus daemon` 或其他会话转发），只按 PID 清理自己启动的进程。

### 4.7 安全调用 GitHub 等外部 API（零泄露模式）

**不要**把真实 GitHub PAT 放进 L2 环境变量或文件里！改用 `boxd-cred-proxy`：

```bash
# 1. 在宿主机/Agent 控制面为当前 VM 注册受限能力令牌（限定域名 + 路径前缀）
CAP_TOKEN=$(curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/capabilities" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"secret_name":"GH_PAT","real_token":"<真实PAT>","allowed_hosts":["api.github.com"],"allowed_path_prefixes":["/repos/medivhc/nexus-next"]}' \
  | python3 -c 'import sys,json; print(json.load(sys.stdin)["capabilityToken"])')

# 2. 在 L2 沙箱内通过 172.16.0.1:7421/forward 代发（真实 PAT 不进 L2 内存或 argv）
# 非白名单域名或路径（含 ..）返回 403；非 https 返回 400；删除 VM 后自动吊销返回 401
curl -sS -X POST http://172.16.0.1:7421/forward \
  -H "X-Boxd-Capability: $CAP_TOKEN" \
  -H "X-Boxd-Target-Url: https://api.github.com/repos/medivhc/nexus-next"
```

确实需要进程直读的临时秘钥可用 `POST /v1/vms/$VM_ID/secrets` `{"name":"KEY","value":"VAL"}`，会直写 L2 `tmpfs /run/secrets/KEY`（`0600`），不落盘、不随 Fork 复制。

### 4.7 任务结束后必须销毁沙箱

```bash
curl -fsS -X DELETE "$BOXD_API_URL/v1/vms/$VM_ID" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "X-Confirm-Delete: $VM_ID"
```

---

## 5. MCP 工具直连（适合支持 MCP 的 Agent 框架）

无状态 Streamable HTTP JSON-RPC 端点：`POST http://127.0.0.1:7420/mcp`（需 Bearer Token；`GET /mcp` 返回 `405`）。

```bash
# 调用示例：sandbox_exec
curl -fsS -X POST "$BOXD_API_URL/mcp" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sandbox_exec","arguments":{"vm_id":"'"$VM_ID"'","cmd":"echo MCP_OK","is_build":false}}}'
```

可用工具一览（26/26 已接通，均含标准 `inputSchema`；完整参数表见 [api-and-mcp-reference.md](./api-and-mcp-reference.md#4-mcp-json-rpc-工具参考26-个全量含-inputschema)）：

| 工具名 | 必填参数 | 可选参数 | 用途 |
| :--- | :--- | :--- | :--- |
| `sandbox_acquire` | - | `project_id`, `branch`, `name`, `vcpus`, `mem_mib`, `setup_cmd`, `owner`, `labels`, `repo`, `ref`, `image`, `stopped_ttl_secs`, `ttl_protected`, `cache_namespace_rw`, `allow_protected_write` | 获取沙箱（支持 `image`、`repo@ref` 模板、TTL 与分支可写 `sccache`） |
| `sandbox_events` | `vm_id` | `limit` | 查询 VM 持久化生命周期事件时间线 |
| `sandbox_fork` | `vm_id` | `count` | 纯磁盘 CoW 冷启动 Fork（继承源 VM `image`） |
| `sandbox_exec` | `vm_id`, `cmd` | `is_build`, `async`, `timeout_secs`, `detach`, `detach_on_timeout` | **同步首选**（自动唤醒 `paused`/`stopped` VM；`detach_on_timeout: true` 超时不杀转后台 `taskId`） |
| `sandbox_exec_async` | `vm_id`, `cmd` | `is_build`, `timeout_secs` | **异步首选**：立即返回 `taskId`，后台运行长构建/测试（完成后附带 `timing`/`sccache`） |
| `sandbox_read_file` | `vm_id`, `path` | `offset`, `limit` | 分页读取 `/data/` 文件（含 `totalBytes` / `truncated`） |
| `sandbox_search` | `vm_id`, `pattern` | `path`, `max_results` | 在 `/data/` 下 `grep -rnI` 搜索（自动跳过 `.git`/`target`/`node_modules`） |
| `sandbox_apply_patch` | `vm_id`, `path`, `target`, `replacement` | - | 经 hex JSON 精确替换文件内容（免 shell 引号踩坑） |
| `sandbox_task_status` | `task_id` | - | 查询异步任务状态、退出码、输出与截断标志 |
| `sandbox_task_cancel` | `task_id` | - | 取消异步任务并向进程组发送 `SIGTERM`/`SIGKILL` |
| `sandbox_tasks_list` | - | `vm_id`, `status`, `limit` | 按条件列出异步任务 |
| `sandbox_task_purge` | - | `vm_id` | 清理已结束的异步任务记录 |
| `sandbox_lease` | `vm_id` | `task_id`, `ttl_seconds` | 创建/续期保活租约（默认 3600s） |
| `sandbox_pin_ssh` | - | `vm_id` | 将 `2222` SSH 中继钉住到指定 VM（省略则解除） |
| `sandbox_snapshot` | `vm_id` | `name` | 创建命名 CoW 快照（自动 `sync` + `fsfreeze`） |
| `sandbox_rollback` | `vm_id` | `snapshot_name` | 原地回滚快照 |
| `sandbox_suspend` | `vm_id` | - | 休眠（优先 `zstd` 内存快照） |
| `sandbox_resume` | `vm_id` | - | 恢复（优先热恢复并自动校准客机 UTC 时钟） |
| `sandbox_delete` | `vm_id`, `confirm` | - | 确认销毁（`confirm` = `vm_id` 或 `name`，并释放名称） |
| `project_warmup` | `project_id` | - | 触发项目异步依赖预热并记录指纹 |
| `project_counter_next` | `project_id`, `name` | `prefix`, `min_value` | 原子分配项目递增编号（如 `R272`），防多会话撞号 |
| `project_fast_check` | `project_id`, `vm_id` | - | 在项目 `workdir` 下执行 `[verify].lint_cmd` |
| `project_fast_test` | `project_id`, `vm_id` | - | 在项目 `workdir` 下执行 `[verify].test_cmd` |
| `sandbox_costs` | - | `project_id`, `owner`, `token_id`, `include_deleted` | 按项目/owner/token 聚合运行时长、磁盘与缓存占用及配额状态 |
| `cache_namespace_grant` | `project_id`, `branch` | `writable`, `allow_protected_write`, `vm_id`, `owner`, `fallback_prefixes`, `max_bytes` | 签发项目分支 `sccache` S3 命名空间授权（运行中 VM 自动写 `/data/.boxd-sccache.env`） |
| `cache_evict` | - | `dry_run`, `namespace_id`, `max_bytes`, `include_protected` | 触发或演练 `sccache` S3 LRU 淘汰（仅主令牌） |

---

## 6. Agent 操作自检清单与常见排障

**禁止事项**：
- 不要将 `BOXD_API_TOKEN`、`PAT` 或 `nxj2-` 加入码输出到日志或提交到仓库。
- 不要尝试往 `http://172.16.0.1:9000/boxd-sccache` 写入（只读防投毒，必返 `403`）；可写分支缓存请走 `172.16.0.1:9002` + `cache_namespace_grant`。
- 不要把源码或 Cargo 缓存写入 `/root` 或 `/opt`（`/` 为只读挂载，统一放 `/data`）。
- 已知边界说明：① `hot-fork-evaluation.md` 为 ADR 方案评估结论（不启用跨 VM 内存热 Fork）；② `boxd` 独立 CLI 需在客户端通过 `cargo build --release -p boxd-cli` 构建安装或直接拷贝；③ SSH 用户名路由网关仅放行 `BOXD_SSH_AUTHORIZED_KEYS`（默认 `/home/boxd/.ssh/authorized_keys`）中登记的客户端公钥。

| 现象 | 原因与快速修复 |
| :--- | :--- |
| `nexus device approve` 报 `not_found` | 使用了短码或已过 10 分钟；重新运行 `nexus join`，改用 `nxj2-` **长加入码** |
| `nexus device approve` 报 `unreachable` | daemon 未连上中继；检查 `nexus relay ls`、`curl https://signal.bewith.link/ping`（应为 200）；代理环境确认带 `NEXUS_LOCAL_CONTROL_TCP=1 NEXUS_RELAY_PROXY_FROM_ENV=1 --relay-only` |
| `curl http://127.0.0.1:7420/v1/vms` 返回 `401` | 缺少或错误的 `Authorization: Bearer $BOXD_API_TOKEN` |
| L2 中 `cargo` 报 `Read-only file system` | 显式设置 `RUSTUP_HOME=/opt/rustup CARGO_HOME=/data/cargo PATH="/opt/cargo/bin:$PATH"` |
| L2 中 `cargo` 无法解析 `mirrors.ustc.edu.cn` | 检查 L2 `/etc/resolv.conf` 是否为 `223.5.5.5` / `119.29.29.29`（若为 `127.0.0.53` 请通知管理员按运维手册修复基础镜像） |
| `sccache` 报错拒绝 RW 凭据 | 镜像默认导出 `SCCACHE_S3_NO_CREDENTIALS=true`；仅 Warmup 写入任务前执行 `unset SCCACHE_S3_NO_CREDENTIALS` |
| `DELETE /v1/vms/:id` 返回 `409` | 必须设置请求头 `X-Confirm-Delete: <vm_id 或 vm_name>` |
| `ssh -p 2222` 连到了另一台 VM 或报 `Permission denied` | 改用用户名路由 `ssh -p 2222 <vm_id>@127.0.0.1`（或 `<name>@127.0.0.1`）；若被拒，请确认客户端公钥已加入 `boxd-l1` 的 `BOXD_SSH_AUTHORIZED_KEYS`（默认 `/home/boxd/.ssh/authorized_keys`） |

---

## 7. 延伸文档（按需查阅）

- 用户手册：[user-manual.md](./user-manual.md)
- 完整 API / MCP / 环境变量参考：[api-and-mcp-reference.md](./api-and-mcp-reference.md)
- 架构与安全模型：[architecture.md](./architecture.md)
- 部署、运维与排障：[operations-runbook.md](./operations-runbook.md)
