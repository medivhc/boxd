# 04. 控制面 Rust Workspace 架构、REST/SSE API 与无状态 MCP

> 导航：[总览](./README.md) | [01 PRD & ADR](./01-prd-and-decisions.md) | [02 隔离与安全](./02-infrastructure-and-security.md) | [03 运行时与存储](./03-runtime-storage-and-scheduling.md) | **04 控制面与 MCP** | [05 适配与编译缓存](./05-onboarding-and-rust-build-cache.md) | [06 路线图与验证](./06-roadmap-and-validation-handoff.md)

## 1. 单体分层 Rust Workspace 结构

借鉴 `perplexityai/SPACE` 的分层依赖治理思路（[ADR-009](./01-prd-and-decisions.md)），`boxd` 编译为单一二进制（零 K8s / 零 PostgreSQL），但源码按严格单向依赖分层，避免底层存储或 VMM 细节污染调度与 API：

```text
boxd/
├── Cargo.toml
├── crates/
│   ├── boxd-foundation/     # L10：Firecracker API 客户端、CoWBackend (ZFS/btrfs)、vsock 拨号器、netns/nftables
│   ├── boxd-domain/         # L20：VM 状态机、两级休眠与 LRU 5m 防抖、编译队列信号量、boxd-project.toml 解析
│   ├── boxd-store/          # L30：SQLite (sqlx) 持久化（VM/Snapshot/Operation 幂等表/最近 200 条 exec 日志）
│   ├── boxd-api/            # L40：Axum REST API、无状态 Streamable HTTP /mcp、SSE /v1/events/stream、rust-embed /ui
│   └── boxd-server/         # L50：主入口二进制（整合配置加载、MinIO 健康检查、SSH TCP Proxy 与优雅停机）
└── crates/
    └── boxd-guest/          # 静态 musl 编译进 dev-full.ext4 的 Guest Agent（AF_VSOCK :5000）
```

## 2. 强幂等异步 Operation 与核心 REST API

所有控制面接口仅监听 L1 `127.0.0.1:7420`，经 Nexus `boxd-api` 单向私有暴露（详见 [02-infrastructure-and-security.md](./02-infrastructure-and-security.md)）。

### 2.1 通用契约规范（对齐 InstaBox 工程实践）
- **异步状态机**：所有 VM 生命周期与项目预热写操作立即返回 `202 Accepted` + `operationId`；同一 VM 并发写操作返回 `409 operation_conflict`。
- **强幂等与防误删**：所有写请求支持 `Idempotency-Key`（SQLite 保留 7 天，参数冲突返回 `409 idempotency_conflict`）；删除操作强制要求请求头 `X-Confirm-Delete: <id-or-name>`（缺失返回 `409 delete_confirmation_required`）。
- **离线可查日志**：SQLite 持久化每台 VM 最近 **200 条 `exec` 记录及每条前 64 KiB stdout/stderr**，即使 VM 已进入 `Stopped` 冷休眠或已销毁前归档仍可查询。

### 2.2 核心 REST 端点一览

| 方法与路径 | 用途 | 关键机制 |
| :--- | :--- | :--- |
| `POST /v1/projects` | 注册/更新仓库的 `boxd-project.toml` 配方 | 接收由探路 Agent 生成并经人工确认的配方，校验 Lockfile 列表 |
| `POST /v1/projects/{id}/warmup` | 手动或 Webhook 触发依赖增量预热 | 计算多 Lockfile 联合指纹；仅受信任 Warmup VM 拥有 MinIO RW 写权限 |
| `POST /v1/vms` | 从项目预热快照创建隔离 L2 沙箱 | `CoWBackend::clone` + 冷启动 + `vsock` 注入单仓 PAT 至 `tmpfs` |
| `POST /v1/vms/{id}/fork` | 宿主机原生 CoW 分叉（1–5 台） | 源机 `fsfreeze` + CoW 克隆 + 并行冷启动，自动打标 `fork-of=<source_id>` |
| `POST /v1/vms/{id}/restore` | 就地回滚到指定快照 | 停止 → `CoWBackend::rollback` → 冷启动，保留原 VM ID 与连接地址 |
| `POST /v1/vms/{id}/exec` | 执行命令（同步 / SSE 流 / 后台作业） | 自动唤醒休眠机 + 申请编译队列槽位 + 输出尾部截断防撑爆 Agent 上下文 |
| `GET /v1/vms/{id}/jobs` | 查看/拉取后台作业日志或终止作业 | 对应 `jobs ls / logs / wait / kill`，支持停止后离线回看 |
| `PUT /v1/vms/{id}/activity-leases/{taskId}` | 申请或续约保活租约 | `ttlSeconds` (30–3600)，防止长静默编译或测试任务被 LRU 误休眠 |
| `PUT /v1/vms/{id}/files` | 上传文件或 Git Patch（预留本地同步口） | 单文件 `>= 64 MiB` 支持 4 路并行分片 PUT，避开 `vsock` 吞吐瓶颈 |
| `GET /v1/events/stream` & `GET /ui` | 全局实时 SSE 状态流与嵌入式单页控制台 | 推送 L1 资源水位、热/冷休眠数、编译队列、`sccache` 命中率与一键操作 |

## 3. 无状态 Streamable HTTP MCP（`POST /mcp`）

严格遵循无状态 MCP 设计（无 `Mcp-Session-Id`，`GET /mcp` 返回 `405 Method Not Allowed`），每次 JSON-RPC 请求携带 `Authorization: Bearer <token>` 或 `X-API-Key`，使多台设备上的 Claude Code / Codex / OpenCode / Gemini CLI 可随时重连而无需维护会话状态。

| MCP 工具名 | 映射能力 | 关键返回与防护 |
| :--- | :--- | :--- |
| `project_warmup` | 触发指定项目增量预热 | 返回 `operationId` 与 Lockfile 联合指纹 |
| `sandbox_acquire` | 从项目最新预热快照领走 1 台隔离沙箱 | 返回 `vm_id`、冷启动耗时与可用状态 |
| `sandbox_fork` | 从现有运行中沙箱分叉 1–5 台并行探索分支 | 自动 `fsfreeze` + 纯磁盘 CoW 冷启动 |
| `sandbox_exec` | 在沙箱内执行命令（支持 `background: true`） | 返回退出码、精简 stdout/stderr 与作业 ID |
| `sandbox_snapshot` / `sandbox_rollback` | 创建命名快照或原地回滚 | 支持 Agent 试错失败后 1 秒回滚 |
| `sandbox_suspend` / `sandbox_resume` / `sandbox_delete` | 手动休眠、唤醒与销毁 | 删除工具内置名称二次确认参数 |
| `project_fast_check` / `project_fast_test` | 封装 `boxd-project.toml` 中声明的标准 lint/test 命令 | 强制注入编译信号量排队，输出结构化失败摘要 |

## 4. 内置极简实时状态页（`GET /ui`）

通过 `rust-embed` 编译进 `boxd` 单二进制的零构建轻量单页（原生 HTML + Alpine/HTMX 或纯 Vanilla JS + `EventSource`），经 Nexus 私有地址在电脑或手机浏览器直接打开：
- **顶部水位条**：L1 CPU / RAM / 200G 存储占用、热休眠（`Paused`）与冷休眠（`Stopped`）计数、MinIO `sccache` 实时命中率。
- **沙箱卡片列表**：每台 VM 的项目名、分支、状态、剩余 LRU 冷却时间、最近一次 `exec` 耗时，提供**一键休眠 / 唤醒 / 回滚 / 销毁**按钮。
- **实时抽屉**：点击任意 VM 查看 `exec` 实时 SSE 日志流与当前编译排队状态；Phase 2 支持在页面直接审阅并确认探路生成的 `boxd-project.toml` 草案。
