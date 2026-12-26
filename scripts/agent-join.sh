#!/bin/bash
# agent-join.sh — 一条命令加入 Nexus 现网（给 AI Agent / 新设备用）
#
# 用法:
#   curl -fsSL https://bewith.link/agent.sh | bash
#   curl -fsSL https://bewith.link/agent.sh | bash -s -- --name my-agent-01
#   bash agent-join.sh [--name NAME] [--data-dir DIR] [--wait SECONDS] [--dry-run]
#
# 做什么: 检测是否已入网 -> 未装则下载 nexus（GitHub 直连/加速代理轮试 + SHA256 校验）
#         -> 启动 daemon 指向现网中继 -> 生成 nxj2- 长加入码并打印
#         -> 等待管理员在 anchor 批准（默认等 180s，可 --wait 0 跳过）
# 不做什么: 不含任何令牌/秘钥；boxd 令牌仍需管理员另行签发（见 https://bewith.link/agent）。
# 幂等: 重复运行复用已装二进制与 daemon；已入网直接报告状态退出。
set -euo pipefail

VER="0.6.13"
RELAY="https://signal.bewith.link"
RENDEZVOUS1="https://signal.bewith.link/pkarr"
RENDEZVOUS2="http://124.221.50.187:3341/pkarr"
DOC_URL="https://bewith.link/agent"

NAME="${NEXUS_NAME:-}"
DATA_DIR="${NEXUS_DATA_DIR:-}"
WAIT="${AGENT_JOIN_WAIT:-180}"
DRY_RUN=0
while [ $# -gt 0 ]; do
  case "$1" in
    --name) NAME="$2"; shift 2 ;;
    --data-dir) DATA_DIR="$2"; shift 2 ;;
    --wait) WAIT="$2"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) sed -n '2,14p' "$0" 2>/dev/null || true; exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 2 ;;
  esac
done

log() { printf '[agent-join] %s\n' "$*"; }
die() { printf '[agent-join] 错误: %s\n' "$*" >&2; exit 1; }

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
  Linux) ;;
  *) die "本脚本只支持 Linux（当前 $OS）。其他平台请读 $DOC_URL" ;;
esac
case "$ARCH" in
  x86_64|amd64) PKG_ARCH="x86_64" ;;
  aarch64|arm64) PKG_ARCH="aarch64" ;;
  *) die "不支持的架构: $ARCH" ;;
esac

BIN_DIR="${HOME}/.local/bin"
STATE_DIR="${HOME}/.local/state/nexus-agent"
NEXUS_BIN=""
if command -v nexus >/dev/null 2>&1; then
  NEXUS_BIN="$(command -v nexus)"
elif [ -x "$BIN_DIR/nexus" ]; then
  NEXUS_BIN="$BIN_DIR/nexus"
fi

# nexus 子命令统一带 data-dir（若指定）
nx() {
  if [ -n "$DATA_DIR" ]; then "$NEXUS_BIN" --data-dir "$DATA_DIR" "$@";
  else "$NEXUS_BIN" "$@"; fi
}

is_member() {
  [ -n "$NEXUS_BIN" ] && nx ls 2>/dev/null | grep -q "anchor"
}

if [ -z "$NAME" ]; then
  HOST_SHORT="$(hostname 2>/dev/null | tr -cd 'a-zA-Z0-9-' | cut -c1-16)"
  NAME="agent-${HOST_SHORT:-host}-$((RANDOM % 9000 + 1000))"
fi

if [ "$DRY_RUN" = 1 ]; then
  log "dry-run: 版本=$VER 架构=$PKG_ARCH 设备名=$NAME data-dir=${DATA_DIR:-默认} wait=${WAIT}s"
  log "dry-run: 已装 nexus=${NEXUS_BIN:-无} 已入网=$(is_member && echo 是 || echo 否)"
  exit 0
fi

# 1) 已入网直接收工
if is_member; then
  log "已入网（$("$NEXUS_BIN" --version 2>/dev/null || echo nexus)），名册:"
  nx ls || true
  log "用 boxd 见 $DOC_URL 第 3 节（令牌向管理员索取）。"
  exit 0
fi

# 2) 下载并校验（版本不符也重装）
need_install=1
if [ -n "$NEXUS_BIN" ] && "$NEXUS_BIN" --version 2>/dev/null | grep -q "$VER"; then
  need_install=0
  log "已装 nexus $VER: $NEXUS_BIN"
fi
if [ "$need_install" = 1 ]; then
  PKG="nexus-${VER}-linux-${PKG_ARCH}.tar.gz"
  BASE="https://github.com/medivhc/nexus-next/releases/download/v${VER}"
  TMP="$(mktemp -d)"
  trap 'rm -rf "$TMP"' EXIT
  ok=0
  for SRC in "$BASE" \
    "https://cdn.gh-proxy.org/$BASE" \
    "https://edgeone.gh-proxy.org/$BASE" \
    "https://v6.gh-proxy.org/$BASE" \
    "https://hk.gh-proxy.org/$BASE" \
    "https://gh-proxy.com/$BASE"; do
    log "下载 $PKG <- $SRC"
    if curl -fsSL --connect-timeout 10 -o "$TMP/$PKG" "$SRC/$PKG" \
       && curl -fsSL --connect-timeout 10 -o "$TMP/SHA256SUMS" "$SRC/SHA256SUMS"; then
      ok=1; break
    fi
    log "该源失败，换下一个"
  done
  [ "$ok" = 1 ] || die "所有下载源都失败。手动下载见 $DOC_URL 第 2.1 节（bewith.link/dl 镜像只有旧版 0.6.11，仅作引导）"
  (cd "$TMP" && sha256sum -c SHA256SUMS --ignore-missing) \
    || die "SHA256 校验失败，包不可信，已中止"
  tar xzf "$TMP/$PKG" -C "$TMP"
  mkdir -p "$BIN_DIR"
  install -m 0755 "$TMP/nexus-${VER}-linux-${PKG_ARCH}/nexus" "$BIN_DIR/nexus"
  NEXUS_BIN="$BIN_DIR/nexus"
  log "已安装: $("$NEXUS_BIN" --version) -> $NEXUS_BIN"
  case ":$PATH:" in *":$BIN_DIR:"*) ;; *) log "提示: $BIN_DIR 不在 PATH，后续命令请用全路径 $NEXUS_BIN" ;; esac
fi

# 3) 启动 daemon（已在跑则复用）
mkdir -p "$STATE_DIR"
PID_FILE="$STATE_DIR/daemon.pid"
LOG_FILE="$STATE_DIR/daemon.log"
daemon_running() {
  [ -f "$PID_FILE" ] && kill -0 "$(cat "$PID_FILE")" 2>/dev/null
}
if daemon_running; then
  log "daemon 已在运行 (pid $(cat "$PID_FILE"))"
else
  RELAY_ONLY_ARGS=()
  if [ -n "${https_proxy:-${HTTPS_PROXY:-}}" ] || [ "${NEXUS_RELAY_ONLY:-0}" = 1 ]; then
    # 受限网络（走 HTTP 代理 / UDP 被禁的沙箱容器）
    export NEXUS_LOCAL_CONTROL_TCP=1
    export NEXUS_RELAY_PROXY_FROM_ENV=1
    RELAY_ONLY_ARGS=(--relay-only)
    log "检测到代理环境，使用 relay-only 模式"
  fi
  DATA_DIR_ARGS=()
  [ -n "$DATA_DIR" ] && DATA_DIR_ARGS=(--data-dir "$DATA_DIR")
  log "启动 daemon: name=$NAME relay=$RELAY"
  nohup "$NEXUS_BIN" "${DATA_DIR_ARGS[@]}" daemon \
    --name "$NAME" "${RELAY_ONLY_ARGS[@]}" --transit-udp off \
    --relay "$RELAY" \
    --rendezvous "$RENDEZVOUS1" \
    --rendezvous "$RENDEZVOUS2" \
    >>"$LOG_FILE" 2>&1 &
  echo $! > "$PID_FILE"
  sleep 2
  daemon_running || { tail -20 "$LOG_FILE" >&2 || true; die "daemon 启动失败，日志 $LOG_FILE"; }
  log "daemon 已启动 (pid $(cat "$PID_FILE")，日志 $LOG_FILE)"
fi

# 4) 等中继连通
for i in $(seq 1 15); do
  if nx relay ls 2>/dev/null | grep -q "signal-bewith-link.*已连接\|当前活跃"; then break; fi
  [ "$i" = 15 ] && log "警告: 30s 内未确认中继活跃，继续生成加入码（批准失败时查 $DOC_URL 第 6 节）"
  sleep 2
done

if is_member; then
  log "已入网，名册:"; nx ls || true; exit 0
fi

# 5) 生成长加入码
JOIN_OUT="$(nx join 2>&1)" || { echo "$JOIN_OUT" >&2; die "nexus join 失败"; }
CODE="$(printf '%s\n' "$JOIN_OUT" | grep -o 'nxj2-[a-z0-9]*' | head -1 || true)"
[ -n "$CODE" ] || { echo "$JOIN_OUT" >&2; die "未在 join 输出中找到 nxj2- 长加入码"; }

cat <<EOF

================================================================
设备名: $NAME
长加入码（10 分钟有效，把这一整行发给管理员批准）:

$CODE

管理员在 anchor 上执行:
  nexus --data-dir /var/lib/nexus-anchor5 device approve <长加入码> --name $NAME
批准前不要停 daemon（pid $(cat "$PID_FILE")）。
================================================================
EOF

# 6) 等待批准
if [ "$WAIT" -gt 0 ]; then
  log "等待批准中（最多 ${WAIT}s，Ctrl-C 不影响 daemon）..."
  waited=0
  while [ "$waited" -lt "$WAIT" ]; do
    if is_member; then
      log "入网成功！名册:"
      nx ls || true
      log "下一步用 boxd: 读 $DOC_URL 第 3 节选环境，令牌向管理员索取（推荐受限子令牌 bxd_...）。"
      exit 0
    fi
    sleep 5; waited=$((waited + 5))
  done
  log "等待超时（加入码可能已过期）。批准后运行 '$NEXUS_BIN ls' 验证；码过期就重跑本脚本拿新码。"
else
  log "批准后运行 '$NEXUS_BIN ls' 验证入网；用 boxd 见 $DOC_URL 第 3 节。"
fi
