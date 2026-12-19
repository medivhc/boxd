# 国内网络下载加速与镜像实测清单

本文档记录在 `NU-SH-1217`（国内网络，代理 `http://10.144.144.3:7897`）上**实际测通或淘汰**的下载源，避免后续重装或新增节点踩坑。所有结论均来自 2026-12-19 实测。

## 一、可用且推荐的国内镜像（已实测）

| 用途 | 推荐地址 / 配置 | 实测结果 | 使用位置 |
| :--- | :--- | :--- | :--- |
| **Ubuntu 24.04 Cloud Image** | `https://mirrors.tuna.tsinghua.edu.cn/ubuntu-cloud-images/noble/current/noble-server-cloudimg-amd64.img` | **HTTP 200（0.10s 响应，580 MiB 26s 下完）** | [l0-provision-l1.sh](../scripts/l0-provision-l1.sh) |
| **Ubuntu APT 源（L1）** | `https://mirrors.tuna.tsinghua.edu.cn/ubuntu/`（需直连，加入 `NO_PROXY`） | **HTTP 200（0.11s–0.20s）** | cloud-init `apt.primary` / `apt.security` |
| **Crates.io Sparse Index（中科大）** | `https://mirrors.ustc.edu.cn/crates.io-index/` | **HTTP 200（0.06s）** | 推荐写入 `~/.cargo/config.toml` |
| **Crates.io Sparse Index（清华）** | `https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/` | **HTTP 200（0.11s）** | 备选 |
| **Rustup / Crates.io（字节 RsProxy）** | `https://rsproxy.cn/` | **HTTP 302（0.15s），16s 装完 `rustc 1.100.1` + `cargo` + `clippy` + `rustfmt`** | [l1-install-rust-in-devfull.sh](../scripts/l1-install-rust-in-devfull.sh) |
| **npm / pnpm** | `https://registry.npmmirror.com/` | **HTTP 200（0.04s）** | 烘焙 `dev-full.ext4` 时启用 |
| **Docker Hub 镜像（DaoCloud）** | `https://docker.m.daocloud.io/` | HTTP 401/v2 握手正常（0.04s），但对 `minio/minio` / `minio/mc` 返回 `denied` | 适合常规公开镜像 |
| **S3 服务（`rustfs 1.1.0` 替代 MinIO）** | `docker.1ms.run/rustfs/rustfs:latest` | **810 MB 仅 50s 拉完（~10–15 MB/s）** | 提取 `/usr/bin/rustfs`（静态 musl 二进制）部署至 L1 `/usr/local/bin/rustfs` |
| **Nexus v0.6.11 国内镜像** | `https://bewith.link/dl/nexus-0.6.11-linux-x86_64.tar.gz` | 官方提供（另有 `nexus-0.6.11-android.apk`） | L1/新设备快速下载 |
| **Ubuntu 24.04 `debootstrap`（`dev-full.ext4`）** | `https://mirrors.tuna.tsinghua.edu.cn/ubuntu` | **1m 52s 完成基系统 + `clang`/`mold`/`lld`/`git`/`python3`（扩展 Node `v18.19.1` + `pnpm 12.30.1` + `sshd` + `wasm32` 后实占 `2.4G`）** | [l1-build-dev-full.sh](../scripts/l1-build-dev-full.sh) + [l1-extend-devfull.sh](../scripts/l1-extend-devfull.sh) |
| **L2 DNS（避免 `127.0.0.53` 失效）** | `223.5.5.5` / `119.29.29.29`（阿里/腾讯公共 DNS） | **实测 L2 访问 `mirrors.ustc.edu.cn` `HTTP/2 200`（80+ crates 秒拉）** | chroot 脚本卸载前强制覆盖 `/etc/resolv.conf` |
| **Smoke Rootfs 替代方案** | 清华源 `apt install busybox-static` + 本地 `mkfs.ext4 -d` | **< 2s 生成 64M rootfs** | 替代下载 314 MB `bionic.rootfs.ext4`（[p0-task2-fc-smoke.sh](../scripts/p0-task2-fc-smoke.sh)） |

## 二、已淘汰 / 不可用源（勿再尝试）

| 源 / 地址 | 实测结果 | 说明 |
| :--- | :--- | :--- |
| `https://mirrors.ustc.edu.cn/ubuntu-cloud-images/...` | HTTP 403 | 改用清华源 |
| `https://ghfast.top/` | DNS 无法解析 | 不可用 |
| `https://ghproxy.net/` | 连接超时（6s） | 不可用 |
| `https://gh-proxy.com/` | 0 B/s 超时（6s） | 不可用 |
| `https://mirror.ghproxy.com/` | 连接超时（6s） | 不可用 |
| `https://dl.min.io/server/minio/...` | **HTTP 410 Gone** | 上游已下线旧路径，迁至 `dl.min.io/aistor/...` |
| `https://dl.min.io/client/mc/...` | **HTTP 410 Gone** | 上游已下线旧路径，迁至 `dl.min.io/aistor/...` |
| `docker.m.daocloud.io/minio/{minio,mc}` | `denied` | 未在镜像白名单 |
| `quay.m.daocloud.io/minio/minio` | `denied` | 未在镜像白名单 |
| `docker.xuanyuan.me` | 需开通免费版账号 | 不适用于零配置脚本 |

## 三、直连 vs 代理实测策略

当前代理 `10.144.144.3:7897` 对 API 小请求延迟低，但大文件下载明显限速（约 45–55 KB/s），因此遵循以下规则：

1. **国内镜像站全部直连（写入 `NO_PROXY`）**：`mirrors.tuna.tsinghua.edu.cn`、`mirrors.ustc.edu.cn`、`rsproxy.cn`、`registry.npmmirror.com`、`docker.m.daocloud.io`。
2. **GitHub Release / AWS S3 大文件优先直连（`--noproxy '*'`）**：实测 `nexus-0.6.11`（16 MB）与 `vmlinux-6.1.155`（42.2 MB）直连初始速度显著高于代理（130–975 KB/s vs 45–55 KB/s）。
3. **小请求/API 保留代理**：GitHub REST API（0.38s HTTP 200）。
4. **MinIO / `mc` 大体积二进制**：`dl.min.io/aistor/minio`（265 MB）与 `mc`（111 MB）走代理预计需 1–2 小时，建议优先从国内 Docker 镜像（如 `docker.m.daocloud.io`）或离线拷贝提取静态二进制。

## 四、推荐 Cargo 国内镜像配置片段

```toml
# 写入 ~/.cargo/config.toml 或 L2 镜像的 /etc/cargo/config.toml（仅国内节点启用）
[source.crates-io]
replace-with = 'ustc'

[source.ustc]
registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"

[net]
git-fetch-with-cli = true
```
