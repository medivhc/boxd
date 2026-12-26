# Agent 接入指南：加入 Nexus 现网并使用 boxd 开发

> 更新：2026-12-26。适用：Nexus **v0.6.13**（现网正从 0.6.12 向 0.6.13 过渡，`boxd-l1` 当前 0.6.12）、boxd 仓库 main **API 2.7**（现网部署版本以 `/v1/health` 的 `api_version` 实查为准，合并进 main 不等于已部署；下文标注 2.6/2.7 的能力先核对版本号再用）。
> 自包含：Agent 只读本文件即可完成「判断是否已入网 → 未入网则下载并入网 → 已入网则选合适的 boxd 环境 → 编译/测试 → 回收」。
> 安全红线：本文不含任何真实 Token、PAT 或加入码。秘密只向用户/管理员索取、只经环境变量在运行时传入，禁止打印、写文件、提交 Git。经第三方加速代理下载的包**必须校验 SHA256** 后才能运行。

---

## 0. 先判断你处于哪种状态（不要盲目重装/重新入网）

> Linux 新设备可一条命令入网：`curl -fsSL https://bewith.link/agent.sh | bash`
> （脚本正本在 boxd 仓 `scripts/agent-join.sh`，下载带加速轮试+SHA256 校验、自动起 daemon、
> 打印长加入码并等待批准；已入网会直接报告状态。介意 `curl | bash` 就先下载脚本审阅再跑，
> 或按下面手动流程走。）

```bash
command -v nexus && nexus --version     # 有没有装、什么版本
nexus ls                                # 能列出名册 = 已入网且 daemon 在跑
nexus relay ls                          # 有一条中继“当前活跃” = 中继通
nexus ls boxd-l1                        # 能看到 boxd-l1/boxd-api 与 boxd-l1/boxd-ssh
```

| 状态 | 判定 | 去向 |
| :--- | :--- | :--- |
| **A. 已入网** | `nexus ls` 能看到名册（含 `anchor`、`boxd-l1`） | 跳过第 2 节，直接第 3 节选 boxd 环境 |
| **B. 装过、身份还在、daemon 没跑** | `nexus ls` 报错/连不上，但数据目录（默认 `~/.local/share/nexus`，或当初的 `--data-dir`）还在 | 用第 2.3 节原参数重启 daemon，**不用重新批准**；起来后按 A 处理 |
| **C. 只有 `nxa1-` Agent 凭据** | 用户给了 `nxa1-...`，本机无 daemon/身份 | 不入网。`export NEXUS_AGENT="nxa1-..."` 后用 `nexus run --use boxd-l1/boxd-api -- <cmd>` 受控调用（第 3.2 节） |
| **D. 什么都没有** | 无 `nexus` 命令，或数据目录已丢/被 revoke | 第 2 节全流程：下载 → 起 daemon → 长加入码 → 管理员批准 |

注意：

- **版本要齐**：Release 说明要求所有设备同一版本。现网过渡期 0.6.12/0.6.13 并存可入网，但若出现「anchor 看你在线、你看别人全离线」的非对称判定，先查自己与对方版本是否一致，升到 0.6.13 再排查，不要先改中继配置。
- 共享机器上多个 Agent 并存时，各自用独立 `--data-dir` 和独立设备名；**绝不覆盖/复用别人的数据目录**，那等于冒用其身份。
- 设备名全网唯一（含已离线旧设备）。起名带用途+后缀，如 `agent-<用途>-<随机4位>`，批准时管理员也可改名。

## 1. 现网参数（固定）

| 角色 | 值 |
| :--- | :--- |
| Nexus 版本 | **v0.6.13**（GitHub `medivhc/nexus-next`，2026-12-25 发布） |
| 入网中继（relay，只填这一个） | `https://signal.bewith.link` |
| 碰头（rendezvous，两个都填） | `https://signal.bewith.link/pkarr`、`http://124.221.50.187:3341/pkarr` |
| 管理设备（批准方） | `anchor` |
| boxd 宿主机节点 | `boxd-l1`（发布 `boxd-l1/boxd-api` http、`boxd-l1/boxd-ssh` tcp） |
| boxd API 版本 | 仓库 main `2.7`；现网以 `GET /v1/health` 返回的 `api_version` 为准，先核对再用新接口 |

入网后其余自建中继（gcp-tw、腾讯 3343/3341 等）由网络自动下发组成共享池，**不要手工把一串中继都填进启动参数**；入网只填 signal。

## 2. 未入网：下载、启动、批准

### 2.1 下载 nexus（含 GitHub 加速决策树）

包名：`nexus-0.6.13-linux-x86_64.tar.gz`（arm64 换 `linux-aarch64`；Windows 为 `.zip`，含 `wintun.dll` 与 `management/`，须同目录）。同目录有 `SHA256SUMS`。

按顺序试，任一成功即停；每源给连接超时，不要在一个源上无限等：

1. **GitHub 直连**（海外/能直连时最快最可信）：
   `https://github.com/medivhc/nexus-next/releases/download/v0.6.13/nexus-0.6.13-linux-x86_64.tar.gz`
2. **GitHub 加速代理**（国内网络；用法 = 代理前缀 + 完整 GitHub URL）。大文件实测顺序：
   `https://cdn.gh-proxy.org/`（72MB 包约 28MB/s，大文件首选）→ `https://edgeone.gh-proxy.org/` → `https://v6.gh-proxy.org/` → `https://hk.gh-proxy.org/` → `https://gh-proxy.com/`（小文件快、大文件限速）→ `https://ghproxy.net/`（慢）。
   注意：代理可用性随网络与时间变化（有的网络上全部超时），轮试即可；`ghfast.top` 多次实测 403/DNS 失败，排最后或跳过。
3. **自建镜像**（仅作引导）：`https://bewith.link/dl/nexus-0.6.11-linux-x86_64.tar.gz`。
   ⚠️ 该镜像**只有 0.6.11**（2026-12-26 实测 0.6.12/0.6.13 均为 404）。用它入网后必须尽快按上面 1/2 升到 0.6.13，不要长期停在 0.6.11。

```bash
VER=0.6.13; PKG=nexus-$VER-linux-x86_64.tar.gz
BASE=https://github.com/medivhc/nexus-next/releases/download/v$VER
for SRC in "$BASE" \
  "https://cdn.gh-proxy.org/$BASE" \
  "https://edgeone.gh-proxy.org/$BASE" \
  "https://v6.gh-proxy.org/$BASE" \
  "https://hk.gh-proxy.org/$BASE" \
  "https://gh-proxy.com/$BASE"; do
  curl -fL --connect-timeout 10 -C - -o "$PKG" "$SRC/$PKG" && \
  curl -fL --connect-timeout 10 -o SHA256SUMS "$SRC/SHA256SUMS" && break
done
sha256sum -c SHA256SUMS --ignore-missing   # 必须 OK，否则换源重下，禁止运行未校验的包
tar xzf "$PKG"
sudo install -m 0755 nexus-$VER-linux-x86_64/nexus /usr/local/bin/nexus
# 可选：nexus ui 的本机管理页
sudo mkdir -p /usr/local/share/nexus && sudo cp -R nexus-$VER-linux-x86_64/management /usr/local/share/nexus/
nexus --version   # 期望 nexus 0.6.13
```

无 sudo 时把二进制放进自己 PATH 内的目录即可，不必装系统路径。

同样的加速法适用于在国内网络 `git clone` GitHub 仓库：
`git clone https://cdn.gh-proxy.org/https://github.com/<owner>/<repo>.git`（失败依次换前缀，最后直连）。
国内镜像站（crates 用 `mirrors.ustc.edu.cn`、npm 用 `registry.npmmirror.com`、apt 用清华源）应**直连**，若环境有 HTTP 代理，把它们加进 `NO_PROXY`；GitHub 大文件也常是直连快于走代理，可 `--noproxy '*'` 对比一次再定。

### 2.2 启动 daemon

普通网络（能直连公网）：

```bash
# 长期运行：交给系统服务托管（开机自启、崩溃重启）
nexus daemon install \
  --name <你的唯一设备名> \
  --transit-udp off \
  --relay https://signal.bewith.link \
  --rendezvous https://signal.bewith.link/pkarr \
  --rendezvous http://124.221.50.187:3341/pkarr
nexus daemon status
```

受限网络（容器/沙箱、只能走 HTTP 代理、UDP 被禁）：

```bash
NEXUS_LOCAL_CONTROL_TCP=1 NEXUS_RELAY_PROXY_FROM_ENV=1 nohup nexus daemon \
  --name <你的唯一设备名> --relay-only --transit-udp off \
  --relay https://signal.bewith.link \
  --rendezvous https://signal.bewith.link/pkarr \
  --rendezvous http://124.221.50.187:3341/pkarr \
  > /tmp/nexus-daemon.log 2>&1 &
```

- `--transit-udp off`：Agent 节点默认不给别人做转接。只有公网服务器且管理员明确要求时才开（并放行 UDP 34342）。
- 身份在数据目录（默认 `~/.local/share/nexus`，或 `--data-dir` 指定，之后所有命令带同一 `--data-dir`）。重启不用重新批准；数据目录丢失 = 新设备，回到状态 D。
- 先自检中继再生成加入码：`curl -fsS https://signal.bewith.link/ping` 应 200，`nexus relay ls` 应有活跃中继。中继不通时生成的码批准必失败。

### 2.3 生成长加入码并请求批准

```bash
nexus join
```

输出两个码，**10 分钟有效**：短码（`7KQ4M-9XZ21` 形）依赖碰头、常 `not_found`，**不用**；把 **`nxj2-` 开头的长加入码**完整交给用户/管理员，批准前保持 daemon 在线不要停。管理员在 `anchor` 上执行：

```bash
nexus --data-dir /var/lib/nexus-anchor5 device approve <nxj2-长加入码> --name <你的设备名>
```

批准成功打印新名册版本。过期/`not_found` 就重新 `nexus join` 发新长码，不要反复重试旧码。

### 2.4 验证入网

```bash
nexus relay ls        # 至少一条中继“当前活跃”
nexus ls              # 看到 anchor、boxd-l1 等名册及在线状态
nexus ls boxd-l1      # 看到 boxd-l1/boxd-api (http)、boxd-l1/boxd-ssh (tcp)
```

三项都过才算入网完成。若 `boxd-l1` 显示离线但管理员说它在线，多半是版本不一致或中继路径问题（见第 6 节），不要重复入网。


## 3. 已入网：选合适的 boxd 环境

boxd 是 `boxd-l1` 上的 Firecracker L2 沙箱池：每台 L2 是独立 MicroVM，只读根镜像 `dev-full`（预装 Rust/clang/mold/sccache/git/Python/Node 22/pnpm；2.7 起含 playwright-core+chrome-headless-shell、tcpdump/strace 等调试工具，另有 `android-build` 镜像可选，建机时用 `image` 指定）+ 可写 `/data`（默认 24 GiB）+ `/tmp` 512MiB tmpfs。代码与构建产物一律放 `/data/workspace`，`CARGO_HOME=/data/cargo`（镜像已默认配好中科大 sparse 源、clang+mold、增量关、debug 关，`CARGO_BUILD_JOBS=min(nproc, mem_gib)`）。

### 3.1 先看水位，再按任务选型

```bash
# 映射控制面到本机（端口被占就换一个，如 17420；多会话并行优先用 3.2 的 nexus run 动态端口）
nohup nexus connect boxd-l1/boxd-api --listen 127.0.0.1:7420 > /tmp/nx-boxd-api.log 2>&1 &
nohup nexus connect boxd-l1/boxd-ssh --listen 127.0.0.1:2222 > /tmp/nx-boxd-ssh.log 2>&1 &
curl -fsS http://127.0.0.1:7420/v1/health; echo   # 无需 Token；核对 api_version、build_slots_available/build_queue_depth
curl -fsS http://127.0.0.1:7420/v1/stats; echo    # 活跃 VM 数、TAP 池、编译槽位
export BOXD_API_URL="http://127.0.0.1:7420"
export BOXD_API_TOKEN="<向用户/管理员索取，见 3.3>"
```

| 你的任务 | 选法 |
| :--- | :--- |
| 编译/测试 **nexus-next**（已提交代码） | `project_id=medivhc-nexus-next`（有预热快照+sccache 只读共享缓存，克隆即热）；4 vCPU / 2048 MiB 起，全 workspace 检查给 4096 MiB；`is_build=true`、长任务异步（4.3） |
| 编译/测试**其他仓库** | 先 `GET /v1/projects` 看已注册项目，有对应 `project_id` 才用；没有就不用 `project_id` 建裸机，L2 内 `git clone`（国内网络用 2.1 的加速前缀，依赖走 USTC/npmmirror 镜像） |
| 只跑探针/小脚本/查环境 | 同步 `exec` 短命令即可，不必 SSH；用完即删 |
| 交互式调试、要 PTY、传大包 | SSH 用户名路由：`ssh -p 2222 "${VM_ID}@127.0.0.1"`（多机并行不串台，paused/stopped 自动唤醒；需你的公钥已在授权名单，未授权先找管理员，不要反复试） |
| 多个 Agent 并行 | 每会话独立 `owner` 标签 + 唯一 VM 名（带时间戳/随机后缀）；优先用管理员签发的受限子令牌 `bxd_...`（4.5）；本地端口用 `nexus run` 动态分配，别抢 7420/2222 |
| 任务跨会话/要留现场 | 建保活租约或快照（4.4），并在交付说明里写清 VM 名与快照名；否则默认任务结束销毁 |
| 需要 GitHub PAT 等真秘钥 | 绝不进 L2。用 cred-proxy 能力令牌（4.6）或 `/run/secrets` tmpfs |
| Android 构建 / UI 自动化 | 2.7 起：建机 `image` 选 `android-build`；UI 自动化用镜像预置 Playwright+headless Chrome（环境变量已导出） |
| 有 boxd CLI 的客户端 | 可用 `boxd connect/ssh/exec/logs/events/netcheck/template/token/counter` 代替手写 curl（需自行构建 `crates/boxd-cli` 或拷贝二进制） |

编译槽位只有 2 个（`build_slots_capacity`）：`is_build=true` 的任务会排队，这是保护宿主内存的正常行为，不要改成 `false` 绕过。

### 3.2 不想常驻转发时：`nexus run`

```bash
nexus run --use boxd-l1/boxd-api -- sh -c 'curl -fsS "$BOXD_API_URL/v1/health"'
```

自动注入 `BOXD_API_URL`、动态本地端口、退出释放。状态 C（只有 `nxa1-` 凭据）也走这条：先 `export NEXUS_AGENT="nxa1-..."`。

### 3.3 Token 怎么拿（按优先级）

1. **受限子令牌 `bxd_...`**（推荐）：管理员用主令牌签发，限定 owner/project/VM 白名单+scope+TTL，越权 403、吊销后 401。向用户要这个，并说明你的 owner 名与用途。
2. **Vault 注入**：管理员已把 token 写进 Nexus Vault 时，`nexus vault sync` 后经 Vault 运行，零明文。
3. **主令牌 `BOXD_API_TOKEN`**：存放于 `boxd-l1:/etc/boxd/boxd.env`（0600），权限过大，仅管理员明确给时才用；只进环境变量，不落盘、不进日志。

鉴权头：`Authorization: Bearer $BOXD_API_TOKEN`（也支持 `X-API-Key`）。`401` = 缺失/错误/已吊销，不要猜、不要重试刷接口，回去确认令牌。

## 4. boxd 标准流程

### 4.1 创建沙箱

```bash
VM_NAME="agent-dev-$(date +%s)-$RANDOM"   # 名字全局唯一（含已删除记录），必须带后缀
VM_ID=$(curl -fsS -X POST "$BOXD_API_URL/v1/vms" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: acq-$VM_NAME" \
  -d "{\"project_id\":\"medivhc-nexus-next\",\"name\":\"$VM_NAME\",\"owner\":\"<你的会话ID>\",\"vcpus\":4,\"mem_mib\":2048}" \
  | python3 -c 'import sys,json; print(json.load(sys.stdin)["vmId"])')
echo "VM_ID=$VM_ID"
```

有预热快照的项目会 btrfs reflink 瞬时克隆。网络自检：`GET /v1/vms/$VM_ID/netcheck`（DNS/镜像源/GitHub/swap/磁盘一次查清），环境异常先跑它再报障。

### 4.2 把代码放进沙箱（按场景选一条）

1. **已提交代码：L2 内直接 clone**（首选，绕开中继传包）：
   ```bash
   # exec 里执行；国内网络 GitHub 慢就加加速前缀（见 2.1），失败换前缀或直连
   git clone --depth 1 https://cdn.gh-proxy.org/https://github.com/medivhc/nexus-next.git /data/workspace/src
   ```
2. **本地未提交改动：bundle 直传解压**（tar.gz 一步到位）：
   ```bash
   tar --exclude=.git --exclude=target -czf /tmp/src.tar.gz -C <仓库目录> .
   curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/files/bundle?dest=/data/workspace/src" \
     -H "Authorization: Bearer $BOXD_API_TOKEN" --data-binary @/tmp/src.tar.gz
   ```
3. **大文件/断点续传/服务端直拉**（v2.5+）：`PUT .../files/raw?path=...`（≤64MiB 原始流）、`POST .../files/fetch`（L2 按 URL 直拉+可选 sha256，彻底绕开中继）、`PUT .../files/chunk` + `GET .../files/uploads/<id>` 查续传进度 + `POST .../files/commit`（commit 带 `dest_path` 自动搬入 Guest；`extract=true` 时 `dest_path` 即解压目标目录本身，不会自动去掉 `.tar.gz` 后缀）。
4. **小文件**：`PUT /v1/vms/$VM_ID/files` JSON 直写（仅 `/data/workspace/` 内，禁 `..`）。
5. **SSH/SCP**：`scp -P 2222 /tmp/src.tar.gz "${VM_ID}@127.0.0.1:/data/workspace/"`（用户名路由，见 3.1；公钥未授权会直接拒绝）。

传完在 L2 内校验：`sha256sum` 或 `git -C /data/workspace/src rev-parse HEAD` 与预期一致，再开工。

### 4.3 执行命令与编译

短命令同步、长构建（>300s）必须异步（立即返回 `taskId`，中继断开也不丢状态）：

```bash
# 同步短命令
curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/exec" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" -H "Content-Type: application/json" \
  -d '{"cmd":"rustc --version; df -h /data","timeout_secs":60}'

# 异步构建（is_build=true 进编译队列；Idempotency-Key 防重试重复起任务）
TASK_ID=$(curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/exec" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" -H "Content-Type: application/json" \
  -H "Idempotency-Key: build-$VM_NAME-1" \
  -d '{"async":true,"is_build":true,"timeout_secs":900,
       "cmd":"cd /data/workspace/src && CARGO_TARGET_DIR=/data/workspace/target cargo check -j 2 && sccache --show-stats"}' \
  | python3 -c 'import sys,json; print(json.load(sys.stdin)["taskId"])')
curl -fsS "$BOXD_API_URL/v1/tasks/$TASK_ID" -H "Authorization: Bearer $BOXD_API_TOKEN"          # 轮询状态
curl -fsS "$BOXD_API_URL/v1/tasks/$TASK_ID/log?offset=0&limit=65536&stream=stdout" \
  -H "Authorization: Bearer $BOXD_API_TOKEN"                                                    # 增量日志
# 取消：POST /v1/tasks/$TASK_ID/cancel（杀整个进程组）
```

- sccache 共享缓存默认只读（`SCCACHE_S3_KEY_PREFIX=medivhc-nexus-next/` 命中预热对象）；往只读桶写返回 403 是防投毒设计，不是故障。2.7 起分支可写缓存走 `cache_namespace_grant` 签发命名空间（`172.16.0.1:9002`，带 LRU 上限），不要试图直写只读桶。
- 2.7 起同步 exec 可带 `detach_on_timeout: true`：超时不杀、自动转后台并返回 `taskId`，适合时长不确定的命令。
- 经中继访问时幂等请求可带 2–3 次指数退避重试（1s/2s/4s）；非幂等请求靠 `Idempotency-Key` 去重，不要裸重试建机/起任务。

### 4.4 快照、Fork、休眠、保活

| 操作 | 调用 | 说明 |
| :--- | :--- | :--- |
| 磁盘快照 | `POST /v1/vms/$VM_ID/snapshots` `{"name":"ckpt1"}` | reflink 秒级，自动 sync+fsfreeze |
| 并行 Fork | `POST /v1/vms/$VM_ID/fork` `{"count":2}` | 纯磁盘 CoW 冷启，不复制内存/秘钥 |
| 回滚 | `POST /v1/vms/$VM_ID/restore` `{"snapshot_name":"ckpt1"}` | 停机回滚并重启 |
| 休眠/恢复 | `POST .../suspend` / `POST .../resume` | 内存快照，恢复自动校准时钟；exec/SSH 也会自动唤醒 |
| 保活租约 | `PUT /v1/vms/$VM_ID/activity-leases/<task_id>` `{"ttl_seconds":3600}` | 防空闲 30m 被巡检休眠 |
| 日志 | `GET /v1/vms/$VM_ID/logs?limit=20` | VM 删除后仍可读最近记录 |

### 4.5 多会话隔离（并行必读）

- 建机带 `"owner":"<会话ID>"`（或头 `X-Boxd-Owner`）；带不同 owner 碰他人 VM 返回 `409`，显式 `X-Override-Owner: 1` 才可接管——不要用它接管不属于你的 VM。
- 子令牌 `bxd_...` 只能操作自己的 VM（越权 403），不能签发新令牌。管理员签发：`POST /v1/tokens`（明文只返回一次）；回收：`DELETE /v1/tokens/<tok_id>`。
- 本地卫生：独立 worktree/克隆；只按 PID 清理自己起的 `nexus connect` 转发，禁止广谱 `pkill -f nexus`（会误杀共享 daemon）。

### 4.6 真秘钥零泄露：cred-proxy

不要把 GitHub PAT 放进 L2 环境变量或文件。控制面为当前 VM 注册受限能力令牌（限域名+路径前缀），L2 内经 `http://172.16.0.1:7421/forward` 代发，真实 PAT 不进 L2：

```bash
CAP_TOKEN=$(curl -fsS -X POST "$BOXD_API_URL/v1/vms/$VM_ID/capabilities" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" -H "Content-Type: application/json" \
  -d '{"secret_name":"GH_PAT","real_token":"<真实PAT>","allowed_hosts":["api.github.com"],"allowed_path_prefixes":["/repos/medivhc/nexus-next"]}' \
  | python3 -c 'import sys,json; print(json.load(sys.stdin)["capabilityToken"])')
# L2 内：
curl -sS -X POST http://172.16.0.1:7421/forward \
  -H "X-Boxd-Capability: $CAP_TOKEN" \
  -H "X-Boxd-Target-Url: https://api.github.com/repos/medivhc/nexus-next"
```

非白名单 403、非 https 400、删 VM 后自动吊销 401。确实需要进程直读的临时秘钥用 `POST /v1/vms/$VM_ID/secrets` 写 L2 tmpfs `/run/secrets/<name>`（0600，不落盘、不随 Fork 复制）。

### 4.7 回收（任务结束必做）

```bash
curl -fsS -X DELETE "$BOXD_API_URL/v1/vms/$VM_ID" \
  -H "Authorization: Bearer $BOXD_API_TOKEN" \
  -H "X-Confirm-Delete: $VM_ID"
curl -fsS http://127.0.0.1:7420/v1/stats; echo   # 确认活跃 VM 回落
```

再按 PID 关掉自己起的 `nexus connect` 转发。长期节点保留 daemon 与身份；一次性环境则停 daemon，但**保留数据目录**以便下次免批准回来，确要注销身份先问管理员（revoke 后旧身份不可恢复）。

## 5. MCP 直连（支持 MCP 的框架）

`POST http://127.0.0.1:7420/mcp`（Bearer Token；`GET` 返回 405），无状态 Streamable HTTP JSON-RPC。仓库 main 共 26 个工具（现网以 `api_version` 为准），均含 `inputSchema`；注意 MCP 错误以 HTTP 200 + `{"error":{...}}` 返回，先查 `error` 再读 `result`。完整参数表见仓内 `docs/api-and-mcp-reference.md`。

常用：`sandbox_acquire`（project_id/branch/name/vcpus/mem_mib/setup_cmd/owner/labels/repo/ref/image/TTL/cache_namespace_rw）、`sandbox_exec`（同步，可 `detach_on_timeout`）、`sandbox_exec_async`（长任务，完成后附 timing/sccache）、`sandbox_events`（生命周期时间线）、`sandbox_read_file`、`sandbox_search`、`sandbox_apply_patch`、`sandbox_snapshot`/`sandbox_rollback`/`sandbox_fork`、`sandbox_suspend`/`sandbox_resume`、`sandbox_lease`、`sandbox_pin_ssh`、`sandbox_task_status`/`sandbox_task_cancel`/`sandbox_tasks_list`、`sandbox_delete`（confirm=vm_id 或 name）、`project_warmup`、`project_fast_check`、`project_fast_test`、`project_counter_next`（原子分配编号防撞号）、`sandbox_costs`（按项目/owner/token 聚合用量与配额）、`cache_namespace_grant`/`cache_evict`（分支可写缓存命名空间与 LRU 淘汰，后者仅主令牌）。

## 6. 排障速查

| 现象 | 处置 |
| :--- | :--- |
| GitHub 下载慢/超时 | 按 2.1 顺序换加速前缀；大文件优先 cdn.gh-proxy.org；镜像站直连并加 `NO_PROXY`；实在不行用 bewith 镜像 0.6.11 引导入网后升级 |
| SHA256 校验失败 | 包被代理篡改/截断，换源重下，禁止运行 |
| 批准 `not_found` | 用了短码或长码超 10 分钟；重新 `nexus join` 发新长码 |
| 批准 `unreachable` | daemon 没连上中继：查 `nexus relay ls`、`curl https://signal.bewith.link/ping`；代理环境确认两个环境变量+`--relay-only` |
| 入网后看别人全离线、别人看你在线 | 先查版本是否一致（升 0.6.13），再查中继活跃状态；不要重复入网、不要乱填中继列表，报告管理员并附 `nexus ls` 与 `nexus relay ls` 输出 |
| `boxd-l1` 在名册里离线 | 等几分钟重试；仍离线报告管理员（可能是宿主/daemon 问题），不要自己改 boxd 配置 |
| 本机 7420/2222 被占 | 换端口映射，或用 `nexus run` 动态端口；不要杀别人的转发 |
| boxd 接口 `401` / `403` | 401=令牌缺失/错误/吊销；403=子令牌越权（碰了别人的 VM/project）。确认令牌与 owner，不要刷重试 |
| 建机 `500` 撞名 | VM 名全局唯一，换带时间戳/随机后缀的名字 |
| 删除 `409` | 缺 `X-Confirm-Delete: <vm_id 或 vm_name>` 头；或 owner 不符 |
| L2 里 cargo 只读报错 | 代码放 `/data/workspace`，确认 `CARGO_HOME=/data/cargo`（镜像默认已配） |
| L2 里解析不了镜像域名 | 跑 `GET /v1/vms/$VM_ID/netcheck` 看 DNS（应为 223.5.5.5/119.29.29.29），异常报告管理员 |
| sccache 写 403 | 只读共享缓存的正常防投毒行为，忽略 |
| SSH 连错 VM/被拒 | 用用户名路由 `${VM_ID}@127.0.0.1`；被拒多半公钥未授权，找管理员加，不要换 root 反复试 |

## 7. 交付自检清单

- [ ] 状态判定正确（A/B/C/D），没有重复入网、没有覆盖他人身份
- [ ] nexus 版本 0.6.13 且包经 SHA256 校验
- [ ] `nexus ls` 能看到 `boxd-l1` 在线，已记录 `/v1/health` 的 `api_version` 并按该版本用接口
- [ ] VM 带唯一名+owner，代码版本（commit/sha256）在 L2 内校验过
- [ ] 长构建走异步+`is_build=true`，结果以任务终态和日志为准，不以「已提交」为准
- [ ] 真秘钥没进 L2、没进日志/仓库；令牌只在环境变量里
- [ ] 任务结束 VM 已删、stats 回落、自己的转发已按 PID 关闭；要留现场的已写明 VM/快照名
