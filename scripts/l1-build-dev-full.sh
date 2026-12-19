#!/usr/bin/env bash
set -euo pipefail

# Builds the full shared read-only `dev-full.ext4` toolchain image inside L1 using China mirrors:
# - Ubuntu 24.04 base via Tsinghua `debootstrap`
# - clang, mold, git, openssh-server, pkg-config, libssl-dev, python3
# - rustup + stable toolchain via rsproxy.cn / USTC crates.io sparse mirror
# - sccache >= v0.21.0 + /etc/profile.d/boxd-sccache.sh (NO_CREDENTIALS + READ_ONLY -> 172.16.0.1:9000)
# - boxd-guest + /sbin/boxd-init

OUT="${BOXD_DEV_ROOTFS:-/var/lib/boxd/images/dev-full-v1.ext4}"
SIZE="${BOXD_DEV_ROOTFS_SIZE:-8G}"
MIRROR="${BOXD_APT_MIRROR:-https://mirrors.tuna.tsinghua.edu.cn/ubuntu}"
GUEST_BIN="${BOXD_GUEST_BIN:-/usr/local/bin/boxd-guest}"
SCCACHE_BIN="${BOXD_SCCACHE_BIN:-/usr/local/bin/sccache}"

[[ -x "$GUEST_BIN" ]] || { echo "Missing $GUEST_BIN"; exit 1; }
[[ -x "$SCCACHE_BIN" ]] || { echo "Missing $SCCACHE_BIN"; exit 1; }

if ! command -v debootstrap >/dev/null 2>&1; then
  sudo env DEBIAN_FRONTEND=noninteractive apt-get update -qq
  sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq debootstrap >/dev/null
fi

MNT="$(mktemp -d /var/lib/boxd/storage/devfull-build.XXXXXX)"
cleanup() {
  sudo umount "$MNT/proc" "$MNT/sys" "$MNT/dev" "$MNT" 2>/dev/null || true
  rmdir "$MNT" 2>/dev/null || true
}
trap cleanup EXIT

sudo rm -f "$OUT"
truncate -s "$SIZE" "$OUT"
mkfs.ext4 -F -q "$OUT"
sudo mount -o loop "$OUT" "$MNT"

echo "=== 1. debootstrap noble from Tsinghua mirror ==="
sudo debootstrap --variant=minbase noble "$MNT" "$MIRROR"

echo "=== 2. Copy boxd-guest, sccache, and configure APT/sccache/cargo ==="
sudo install -m 0755 "$GUEST_BIN" "$MNT/usr/local/bin/boxd-guest"
sudo install -m 0755 "$SCCACHE_BIN" "$MNT/usr/local/bin/sccache"
# Pre-create mountpoints because rootfs is mounted strictly read-only (`root=/dev/vda ro`).
sudo mkdir -p "$MNT/data" "$MNT/run/secrets" "$MNT/tmp"
sudo chmod 1777 "$MNT/tmp"
# Public China DNS (AliDNS + DNSPod) so L2 resolves mirrors through L1 NAT without touching RFC1918.
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'EOF'
nameserver 223.5.5.5
nameserver 119.29.29.29
EOF

sudo tee "$MNT/etc/profile.d/boxd-sccache.sh" >/dev/null <<'EOF'
export RUSTC_WRAPPER=/usr/local/bin/sccache
export CC="sccache clang"
export CXX="sccache clang++"
export SCCACHE_BUCKET=boxd-sccache
export SCCACHE_ENDPOINT=http://172.16.0.1:9000
export SCCACHE_REGION=us-east-1
export SCCACHE_S3_USE_SSL=false
export SCCACHE_S3_RW_MODE=READ_ONLY
export SCCACHE_S3_NO_CREDENTIALS=true
export SCCACHE_ALLOW_INCREMENTAL=cache
export SCCACHE_BASEDIRS=/data/workspace
export SCCACHE_IDLE_TIMEOUT=1800
EOF

sudo mkdir -p "$MNT/etc/cargo"
sudo tee "$MNT/etc/cargo/config.toml" >/dev/null <<'EOF'
[build]
rustc-wrapper = "sccache"
incremental = false

[source.crates-io]
replace-with = 'ustc'

[source.ustc]
registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"

[net]
git-fetch-with-cli = true

[target.x86_64-unknown-linux-gnu]
linker = "clang"
rustflags = [
    "-C", "link-arg=-fuse-ld=mold",
    "-C", "split-debuginfo=unpacked",
    "--remap-path-prefix=/data/workspace=.",
]
EOF

sudo tee "$MNT/sbin/boxd-init" >/dev/null <<'INIT'
#!/bin/sh
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t tmpfs -o size=512M,mode=1777 tmpfs /tmp
mount -t tmpfs -o size=4M,mode=0700 tmpfs /run/secrets
if [ -b /dev/vdb ]; then
  mount -t ext4 -o noatime,commit=60 /dev/vdb /data || echo "WARN: failed to mount /dev/vdb"
fi
[ -f /etc/profile.d/boxd-sccache.sh ] && . /etc/profile.d/boxd-sccache.sh
[ -f /etc/profile.d/boxd-rust.sh ] && . /etc/profile.d/boxd-rust.sh
export BOXD_GUEST_LISTEN=vsock:5000
export RUST_LOG=info
exec /usr/local/bin/boxd-guest
INIT
sudo chmod 0755 "$MNT/sbin/boxd-init"

sudo tee "$MNT/etc/apt/sources.list" >/dev/null <<EOF
deb $MIRROR noble main restricted universe multiverse
deb $MIRROR noble-updates main restricted universe multiverse
deb $MIRROR noble-security main restricted universe multiverse
EOF

sudo mount -t proc proc "$MNT/proc"
sudo mount -t sysfs sysfs "$MNT/sys"
sudo mount --bind /dev "$MNT/dev"
sudo chroot "$MNT" /bin/bash -lc '
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  ca-certificates curl git clang mold lld make pkg-config libssl-dev python3 bash coreutils procps
apt-get clean
rm -rf /var/lib/apt/lists/*
'

sudo umount "$MNT/proc" "$MNT/sys" "$MNT/dev" "$MNT"
ls -lh "$OUT"
echo "DEV_FULL_BASE_READY: $OUT"
