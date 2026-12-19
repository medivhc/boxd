# 05. 任意仓库 Agent 探路适配与防盲区 Rust 极速编译体系

> 导航：[总览](./README.md) | [01 PRD & ADR](./01-prd-and-decisions.md) | [02 隔离与安全](./02-infrastructure-and-security.md) | [03 运行时与存储](./03-runtime-storage-and-scheduling.md) | [04 控制面与 MCP](./04-control-plane-api-and-mcp.md) | **05 适配与编译缓存** | [06 路线图与验证](./06-roadmap-and-validation-handoff.md)

## 1. Agent 探路式 Onboarding 工作流（D3 落地）

为了适配任意外部或个人 Git 仓库而不写死特定项目，采用**“一次性 Agent 探路 + 永久确定性执行”**模式：
- **Phase 1（零控制面 LLM 维护成本）**：提供一个标准 **Onboarding Skill** 给现有 Coding Agent（Claude Code / Codex / OpenCode）。接入新仓库时，Agent 拉起一台临时 L2 沙箱 → 读取 `README`、`.github/workflows/`、`Cargo.toml`、`tools/` 并实测跑通编译与测试 → 生成确定性的 `boxd-project.toml` → 经你人工确认后执行 `boxd project apply boxd-project.toml`（或提交为仓库内 `.boxd/project.toml`）。
- **Phase 2（可选一键化）**：将探路流程封装为 `POST /v1/projects/onboard`，并在 `/ui` 弹出草案审阅框一键确认固化。

## 2. 通用“共享读 / 隔离写”解耦矩阵

| 路径 / 资产 | 共享策略 | 隔离与防投毒机制 |
| :--- | :--- | :--- |
| `/dev/vda` 只读盘 `dev-full.ext4` | **全 L1 只读共享（0 拷贝）** | 不可写，所有 L2 VM 复用同一物理块与页缓存 |
| `/data/workspace/target/`（固定绝对路径） | **CoW 物理块共享 + 宿主机 MinIO `sccache` 跨机共享** | 每台 L2 逻辑独占可写 `target/`；普通沙箱对 MinIO **只读（RO）**，仅 Warmup VM 可写（RW） |
| `/run/secrets`（Phase 1 单仓 PAT） | **绝不共享** | 挂载为 `tmpfs` 内存盘，VM 停止或打快照自动销毁（Phase 2 升级为宿主机凭证代理，见 [02-infrastructure-and-security.md](./02-infrastructure-and-security.md)） |
| `/artifacts/<project>/<run_id>` | **L1 产物交换区** | 仅通过显式发布/拉取接口读写最终构建物（二进制、`.apk`、`.wasm`） |

## 3. `sccache >= 0.21.0` 防投毒与防命中盲区完整配置（v1.2 实证加固）

基于 `mozilla/sccache` 源码与 2026 Issue/Release 核查（详见 [06-roadmap-and-validation-handoff.md](./06-roadmap-and-validation-handoff.md)），必须同时落实以下 6 条规则，否则会出现 `403` 中断、并发限流或跨沙箱缓存全失：

1. **锁定 `sccache >= v0.21.0`**：修复 `v0.16.0` 中 `SCCACHE_MULTILEVEL_CHAIN=disk,s3` 因 S3 只读导致本地盘也变只读的 Bug（Issue #2773），并获得 2026 新增的 `SCCACHE_ALLOW_INCREMENTAL=cache`（#3020）、Rust `SCCACHE_BASEDIRS`（#2918）、`OUT_DIR` 剥离（#3051）与 ThinLTO 缓存（#3045）。
2. **MinIO RO 策略 + 显式 `READ_ONLY` 双保险**：MinIO RO 策略必须含 `s3:ListBucket` + `s3:GetObject`（见 [02-infrastructure-and-security.md](./02-infrastructure-and-security.md)），且普通 L2 沙箱环境**必须显式注入 `SCCACHE_S3_RW_MODE=READ_ONLY`**，避免多台 VM 并发启动探测 `.sccache_check` 触发 MinIO 限流（Issue #2070）。
3. **固定绝对检出路径 `/data/workspace`**：因 `bin`/`dylib`/`cdylib`/`proc-macro` 不可被 `sccache` 缓存且 `--remap-path-prefix` 含绝对路径本身仍影响键哈希（Issue #2765），统一固定所有项目检出在 `/data/workspace` + CoW 预热 `target/` 是保证高命中率的决定性前提。
4. **同时代理 C/C++ 编译器**：全局注入 `CC="sccache clang"`、`CXX="sccache clang++"`，让 `ring`、`openssl-sys`、`clash-rs` 等 `build.rs` 中的 C/C++ 代码同步进入缓存。
5. **预热与日常完全同参**：Warmup 流水线必须使用与日常 `exec` 完全一致的 `RUSTFLAGS` 同时跑 `cargo clippy --all-targets` 和 `cargo test --workspace --no-run`。
6. **大单体编译超时保护**：针对 Android NDK `clang` 长耗时单文件编译，适当调大 `SCCACHE_IDLE_TIMEOUT=1800`。

### 3.1 普通 L2 沙箱默认环境变量模板（`/etc/profile.d/boxd-sccache.sh`）

```bash
export RUSTC_WRAPPER=/usr/local/bin/sccache
export CC="sccache clang"
export CXX="sccache clang++"
export SCCACHE_BUCKET=boxd-sccache
export SCCACHE_ENDPOINT=http://172.16.0.1:9000
export SCCACHE_S3_USE_SSL=false
export SCCACHE_S3_RW_MODE=READ_ONLY          # Warmup VM 覆盖为 READ_WRITE
export SCCACHE_ALLOW_INCREMENTAL=cache       # sccache >= 0.20.0 新增
export SCCACHE_BASEDIRS=/data/workspace
export SCCACHE_IDLE_TIMEOUT=1800
```

### 3.2 烘焙于 `dev-full.ext4` 的 `/etc/cargo/config.toml`

```toml
[build]
rustc-wrapper = "sccache"
incremental = false

[net]
git-fetch-with-cli = true

[target.x86_64-unknown-linux-gnu]
linker = "clang"
rustflags = [
    "-C", "link-arg=-fuse-ld=mold",
    "-C", "split-debuginfo=unpacked",
    "--remap-path-prefix=/data/workspace=.",
]

[target.wasm32-unknown-unknown]
runner = "wasm-bindgen-test-runner"
rustflags = ["--cfg", "getrandom_backend=\"wasm_js\""]

[target.aarch64-linux-android]
ar = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"
linker = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android28-clang"

[target.x86_64-linux-android]
ar = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"
linker = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/x86_64-linux-android28-clang"
```

## 4. 真实参考案例：`medivhc/nexus-next` 的 `boxd-project.toml`

```toml
[project]
id = "medivhc-nexus-next"
repo_url = "https://github.com/medivhc/nexus-next"
default_branch = "main"
workdir = "/data/workspace"

[runtime]
default_vcpus = 4
default_mem_mib = 8192
isolated_network_namespace = true

[fingerprint]
lockfiles = [
    "Cargo.lock",
    "rust-toolchain.toml",
    "web/package-lock.json",
    "apps/nexus-management/package-lock.json",
    "android/build.gradle",
]

[cache]
sccache_namespace = "medivhc-nexus-next"
shared_artifact_paths = ["target/clash-rs", "android/app/build/outputs"]

[[warmup.steps]]
name = "native-clippy-and-tests"
cmd = "CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo clippy --all-targets -- -D warnings && CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo test --workspace --no-run"

[[warmup.steps]]
name = "wasm-check"
cmd = "cargo check -p nexus-web --target wasm32-unknown-unknown"

[[warmup.steps]]
name = "android-heavy-deps"
cmd = "bash tools/build-clash-rs.sh && cargo ndk -t arm64-v8a check -p nexus-android"

[verify]
lint_cmd = "python3 tools/check.py && cargo clippy --all-targets -- -D warnings"
selective_plan_cmd = "python3 tools/ci_plan.py"
test_cmd = "cargo nextest run --profile agent"
```
