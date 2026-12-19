# `boxd` v2 改进方案与产品计划（基于 `boxd-r254-notes` 实测反馈）

> **输入来源**：Nexus Drive 工作区 `boxd-r254-notes`（提交 `81cdfa1d488a`），收录了 `agent-boxd-nexus-next-dev` 在 `boxd-l1` 上开发 `medivhc/nexus-next` R254 / PR #219 的全程实测问题（`B1`–`B12`）。  
> **目标**：把 `boxd` 从"隔离能力扎实但长任务通道脆弱"升级为 **Agent 可靠执行长构建/多任务开发平台**。

---

## 1. 反馈分析与源码根因定位

对照 [boxd-r254-notes:/01-boxd/boxd-issues.md] 与当前代码，12 项问题的真实根因如下：

| 编号 | 级别 | 现象 | 源码根因定位 |
| :--- | :---: | :--- | :--- |
| **B1** | **P0** | 工作中回场 `sandbox_exec` 报 `502 vm is not running` | ① `BoxdStore::record_exec_log` **未更新 `vms.last_active_at`**（空闲计时仍从启动/恢复时刻算起，导致实测 ~13m 休眠）；② `exec_vm_impl` 对 `Paused` VM 不自动恢复，直接返回底层 `502` |
| **B2** | **P0** | `exec` 同步阻塞 300s 超时，无异步任务 | `boxd-api` 仅提供同步 `POST /v1/vms/:id/exec`，无 `async: true`、无 `task_id` 与状态查询端点 |
| **B3** | **P0** | REST `/v1/vms` 偶发 `Connection reset` | 远端中继延迟较高（`nexus ls` 实测 `3831ms`），客户端无重试；且 `boxd-server` 缺乏纯 MCP 的 `sandbox_lease` / 异步任务工具，迫使 Agent 混用 REST/MCP |
| **B4** | P1 | `nohup ... &` 仍被 `exec` 阻塞超时 | `boxd-guest` `exec_cmd` 使用 `cmd.output().await` 持有 `stdout`/`stderr` 管道，后台子进程未关闭继承 fd 时会永远挂起 |
| **B5** | P1 | 超时后无状态、日志不落库 | 同步 HTTP 断开后 `record_exec_log` 不会被调用，服务端无 `exec_tasks` 持久化状态 |
| **B6** | P1 | 中继偶发 reset 无自动重试 | 通道侧特性；需在 Agent 接入规范提供指数退避重试 + 幂等键 + 异步任务轮询模式 |
| **B7** | P2 | `name` 全局 `UNIQUE`，删后复用报 `500` | `vms.name` 为 `UNIQUE`，软删仅改 `state='deleted'` 未释放名称；且冲突未映射为 `409 Conflict` |
| **B8** | P2 | `boxd-ssh :2222` 只能路由最新活跃 VM | `latest_guest_ip()` 硬编码选最大 `guest_cid`，无法按需钉住指定 VM |
| **B9** | P2 | `/v1/stats` 偶发 reset | 同 B3/B6（中继侧抖动） |
| **B10** | P2 | 休眠阈值/策略不透明 | `/v1/stats` 未暴露 `idle_pause_secs`、`paused_stop_secs`、`max_concurrent_builds`、`auto_resume` |
| **B11** | **P0** | 超时后 `cargo metadata` 变僵尸占内存 1h+ | `boxd-guest` 未以独立进程组（`process_group(0)`）启动命令，也无 `/exec/cancel` 与超时 `killpg` 级联终止 |
| **B12** | **P0** | 7m14s 完整构建远超 300s 同步上限 | 同 B2：无服务端托管的异步任务、输出落盘与取消接口 |

---

## 2. 产品改进方案（4 个里程碑）

### M1：无感生命周期与策略透明（解决 B1、B10）
1. **活跃度精确续期**：`BoxdStore::touch_vm_active(id)` 在每次 `exec`、`snapshot`、异步任务提交/查询、文件上传时刷新 `last_active_at`。
2. **`exec` / `snapshot` 透明自动唤醒**：当目标 VM 处于 `Paused`（或有内存快照但未在内存中运行）时，自动调用 `restore_from_memory_snapshot`（实测 `~212ms`）并发出 `vm_auto_resumed` SSE 事件；若 VM 已被彻底 `Stopped`，返回可读的 `409 Conflict`（含 `resume` 建议）而非晦涩的 `502`。
3. **策略字段公开**：`GET /v1/stats` 新增 `idle_pause_secs`、`paused_stop_secs`、`max_concurrent_builds`、`auto_resume: true`。

### M2：异步任务系统 + 进程组防僵尸（解决 B2、B4、B5、B11、B12）
1. **Guest 进程组隔离、取消与 `detach`（`boxd-guest`）**：
   - 每个命令在独立进程组启动（Unix `process_group(0)`），生成/接收 `exec_id`，注册到活跃进程表。
   - 新增 **`POST /exec/cancel`**（按 `exec_id` 向 `-pgid` 发送 `SIGTERM`，宽限后 `SIGKILL`，彻底消灭 `cargo metadata` 僵尸进程）。
   - 支持 **`timeout_secs`**：Guest 内部超时时自动 `killpg` 并返回 `timed_out: true`、`exit_code: 124`。
   - 支持 **`detach: true`**：`stdin/stdout/stderr` 重定向到 `/dev/null`（或指定日志），立即返回 `pid`，不再卡死 `cmd.output()`（解决 B4）。
   - 同步响应附带 `exec_id`，宿主机超时时主动调用 `POST /exec/cancel`。
2. **控制面持久化异步任务 API（`boxd-store` + `boxd-api`）**：
   - 新增 SQLite 表 **`exec_tasks`**（`id`, `vm_id`, `command`, `is_build`, `status`, `exit_code`, `stdout`, `stderr`, `duration_ms`, `created_at`, `updated_at`）。
   - `POST /v1/vms/:id/exec` 扩展参数：`async`（bool）、`timeout_secs`（u64）、`detach`（bool）：
     - `async: true` 时立即返回 **`202 Accepted`** `{ "taskId", "vmId", "status": "queued" }`，后台独立 Tokio 任务等待 `BuildSemaphore` 并在完成后落库 `exec_tasks` + `exec_logs`（断连不丢状态、7m14s 构建轻松跑通！）。
     - 同步超时时自动调用 Guest `/exec/cancel`、记录超时日志并返回 `504 Gateway Timeout`。
   - 新增 REST 端点：
     - `GET /v1/vms/:id/tasks`（列出该 VM 最近任务）
     - `GET /v1/tasks/:task_id`（查询任务状态与输出，截断至 64 KiB）
     - `POST /v1/tasks/:task_id/cancel`（标记取消并向 Guest 发送 `killpg`）
   - 新增 **MCP 工具（11 → 15）**：`sandbox_exec_async`、`sandbox_task_status`、`sandbox_task_cancel`、`sandbox_lease`。

### M3：VM 名称安全复用与 SSH 目标钉住（解决 B7、B8）
1. **名称释放与语义错误码**：
   - `DELETE /v1/vms/:id` 时将软删行的 `name` 重命名为 `<orig>__del_<id>`，保留全部历史与日志的同时**立即释放原名称**；
   - `POST /v1/vms` 遇 `UNIQUE` 冲突返回 **`409 Conflict`**（而非 `500`）。
2. **SSH 动态目标钉住**：
   - `FirecrackerManager` 增加可选 `pinned_ssh_vm: Option<String>`；
   - 新增 `POST /v1/vms/:id/ssh/pin`（及 `DELETE /v1/ssh/pin` 恢复自动选最新），多 VM 并发时 `127.0.0.1:2222` 也可精准指向指定沙箱。

### M4：中继弹性与文档升级（解决 B3、B6、B9）
1. 通过 M2 的 `sandbox_exec_async` / `sandbox_lease` 让 Agent 全流程可停留在稳定的 MCP 通道。
2. 同步更新 [agent-quickstart.md](./agent-quickstart.md)、[api-and-mcp-reference.md](./api-and-mcp-reference.md)、[sync-changelog.md](./sync-changelog.md)，内置短重试 + 异步任务轮询模板。

---

## 3. 验收标准

| 里程碑 | 实机验收标准（全部需在 `boxd-l1` 上实测通过） |
| :--- | :--- |
| **M1** | ① `exec` 刷新 `last_active_at`；② VM `suspend` 进入 `paused` 后直接调 `exec` **自动热恢复并返回 `exitCode=0`**；③ `/v1/stats` 含 `idle_pause_secs`、`paused_stop_secs`、`auto_resume` |
| **M2** | ① `async: true` 长命令（`sleep 3`）立即返回 `202` + `taskId`，轮询 `/v1/tasks/:id` 拿到 `succeeded` 与完整输出；② `cancel` 终止运行中 `sleep 60` 并确认沙箱内 `ps` **零残留进程**；③ `timeout_secs: 2` 终止 `sleep 30` 返回 `504` 且 `exec_logs` 有记录、`ps` **零残留**；④ `detach: true` 立即返回 `< 500ms` 不阻塞；⑤ 新增 MCP 工具可用 |
| **M3** | ① 删除 `reuse-test` 后再次创建同名 `reuse-test` **成功（`202`）**；② 并发同名创建返回 **`409 Conflict`**；③ `POST /v1/vms/:id/ssh/pin` 后 `GET /v1/vms/:id/ssh` 反映 `pinned: true` 且 `2222` 路由到被钉住 VM |
| **M4** | 全量 `cargo test --workspace` 通过；文档链接校验通过；`boxd-l1` 生产环境零残留测试 VM / TAP |

---

## 4. 实施节奏

1. **阶段 A（立即开发）**：M1 + M2 + M3 代码实现与单元测试（零新增外部 crate）。
2. **阶段 B（部署与实测）**：交叉/本地编译 `boxd-guest`（注入 `dev-full-v1.ext4`）与 `boxd-server`，部署至 `boxd-l1` 逐项跑通 §3 验收标准。
3. **阶段 C（收尾同步）**：更新 `docs/agent-quickstart.md`、`docs/api-and-mcp-reference.md`、`docs/sync-changelog.md` 并提交 Git。
