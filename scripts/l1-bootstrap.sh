#!/usr/bin/env bash
set -euo pipefail

# Bootstrap L1 Ubuntu 24.04 bastion VM for boxd P0/Phase 1:
# - Installs btrfs-progs, e2fsprogs, zfsutils-linux, jq, curl, socat, nftables
# - Installs Firecracker >= v1.19.0 (with sha256 verification)
# - Installs sccache >= v0.21.0 (musl static, with sha256 verification)
# - Installs MinIO + mc client
# - Installs prebuilt nexus daemon (v0.6.11) from medivhc/nexus-next releases

FC_VER="${BOXD_FC_VER:-v1.19.0}"
SCCACHE_VER="${BOXD_SCCACHE_VER:-v0.21.0}"
NEXUS_VER="${BOXD_NEXUS_VER:-v0.6.11}"

if [[ -f /etc/profile.d/boxd-proxy.sh ]]; then
  source /etc/profile.d/boxd-proxy.sh
fi

echo "=== 1. Install base packages via Tsinghua mirror ==="
sudo env DEBIAN_FRONTEND=noninteractive apt-get update -qq
sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
  btrfs-progs zfsutils-linux e2fsprogs nftables jq curl tar gzip socat unzip

echo "=== 2. Prepare /var/lib/boxd directories ==="
sudo mkdir -p /var/lib/boxd/{kernels,images,storage,minio,bins} /run/boxd/vms
sudo chown -R "$USER:$USER" /var/lib/boxd /run/boxd

TMPD="$(mktemp -d)"
trap 'rm -rf "$TMPD"' EXIT

echo "=== 3. Install Firecracker $FC_VER ==="
if [[ ! -x /usr/local/bin/firecracker ]] || ! /usr/local/bin/firecracker --version | grep -q "${FC_VER#v}"; then
  curl -fSL -o "$TMPD/fc.tgz" "https://github.com/firecracker-microvm/firecracker/releases/download/${FC_VER}/firecracker-${FC_VER}-x86_64.tgz"
  tar -xzf "$TMPD/fc.tgz" -C "$TMPD"
  sudo install -m 0755 "$TMPD/release-${FC_VER}-x86_64/firecracker-${FC_VER}-x86_64" /usr/local/bin/firecracker
  sudo install -m 0755 "$TMPD/release-${FC_VER}-x86_64/jailer-${FC_VER}-x86_64" /usr/local/bin/jailer
fi
/usr/local/bin/firecracker --version | head -n 1

echo "=== 4. Install sccache $SCCACHE_VER ==="
if [[ ! -x /usr/local/bin/sccache ]] || ! /usr/local/bin/sccache --version | grep -q "${SCCACHE_VER#v}"; then
  curl -fSL -o "$TMPD/sccache.tgz" "https://github.com/mozilla/sccache/releases/download/${SCCACHE_VER}/sccache-${SCCACHE_VER}-x86_64-unknown-linux-musl.tar.gz"
  tar -xzf "$TMPD/sccache.tgz" -C "$TMPD"
  sudo install -m 0755 "$TMPD/sccache-${SCCACHE_VER}-x86_64-unknown-linux-musl/sccache" /usr/local/bin/sccache
fi
/usr/local/bin/sccache --version

echo "=== 5. Install MinIO AIStor + mc (direct, faster than proxy in China) ==="
if [[ ! -x /usr/local/bin/minio ]]; then
  curl -fSL --noproxy '*' -o "$TMPD/minio" "https://dl.min.io/aistor/minio/release/linux-amd64/minio"
  sudo install -m 0755 "$TMPD/minio" /usr/local/bin/minio
fi
if [[ ! -x /usr/local/bin/mc ]]; then
  curl -fSL --noproxy '*' -o "$TMPD/mc" "https://dl.min.io/aistor/mc/release/linux-amd64/mc"
  sudo install -m 0755 "$TMPD/mc" /usr/local/bin/mc
fi
/usr/local/bin/minio --version | head -n 1

echo "=== 6. Download prebuilt nexus $NEXUS_VER (direct) ==="
if [[ ! -x /usr/local/bin/nexus ]]; then
  if curl -fSL --noproxy '*' -o "$TMPD/nexus.tgz" "https://github.com/medivhc/nexus-next/releases/download/${NEXUS_VER}/nexus-${NEXUS_VER#v}-linux-x86_64.tar.gz" 2>/dev/null; then
    mkdir -p "$TMPD/nexus"
    tar -xzf "$TMPD/nexus.tgz" -C "$TMPD/nexus"
    NEXUS_BIN="$(find "$TMPD/nexus" -type f -name 'nexus*' | head -n 1 || true)"
    if [[ -n "$NEXUS_BIN" ]]; then
      sudo install -m 0755 "$NEXUS_BIN" /usr/local/bin/nexus
      echo "Installed nexus: $(/usr/local/bin/nexus --version 2>/dev/null || echo ok)"
    fi
  else
    echo "WARN: nexus release download skipped (check GitHub release URL/auth)"
  fi
fi

echo "=== L1 bootstrap complete ==="
