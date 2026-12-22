#!/usr/bin/env bash
set -euo pipefail

# v2.2 hardening for dev-full-v1.ext4 (addresses A2, A4, A5, A6, A7 & DNS persistence):
# 1. CARGO_HOME=/data/cargo (writable, never /opt/cargo read-only)
# 2. Safe dynamic CARGO_BUILD_JOBS = min(nproc, max(1, mem_gib)) to stop 2G OOM
# 3. Default CARGO_INCREMENTAL=0, CARGO_PROFILE_DEV_DEBUG=0, CARGO_PROFILE_TEST_DEBUG=0
# 4. Auto-seed /data/cargo/config.toml (USTC sparse + clang/mold) on boot if absent
# 5. Auto-create/enable 4G swapfile on /data when RAM <= 4.5 GiB & /data has >= 10 GiB free
# 6. Ensure AliDNS (223.5.5.5 / 119.29.29.29) before unmounting

IMG="${BOXD_DEV_ROOTFS:-/var/lib/boxd/images/dev-full-v1.ext4}"
[[ -f "$IMG" ]] || { echo "Missing $IMG"; exit 1; }

MNT="$(mktemp -d /var/lib/boxd/storage/harden-v22.XXXXXX)"
cleanup() {
  sudo umount "$MNT" 2>/dev/null || true
  rmdir "$MNT" 2>/dev/null || true
}
trap cleanup EXIT

sudo mount -o loop "$IMG" "$MNT"

sudo tee "$MNT/etc/profile.d/boxd-rust.sh" >/dev/null <<'EOF'
export RUSTUP_HOME=/opt/rustup
export CARGO_HOME=/data/cargo
export PATH="/opt/cargo/bin:$PATH"
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0
export CARGO_PROFILE_TEST_DEBUG=0
if [ -z "${CARGO_BUILD_JOBS:-}" ]; then
  _mem_kb=$(awk '/MemTotal:/ {print $2}' /proc/meminfo 2>/dev/null || echo 2097152)
  _mem_gib=$(( (_mem_kb + 524288) / 1048576 ))
  [ "$_mem_gib" -lt 1 ] && _mem_gib=1
  _cpus=$(nproc 2>/dev/null || echo 2)
  if [ "$_mem_gib" -lt "$_cpus" ]; then
    export CARGO_BUILD_JOBS="$_mem_gib"
  else
    export CARGO_BUILD_JOBS="$_cpus"
  fi
  unset _mem_kb _mem_gib _cpus
fi
EOF

sudo tee "$MNT/usr/local/bin/boxd-guest-setup" >/dev/null <<'EOF'
#!/bin/sh
set -eu
mkdir -p /data/workspace /data/cargo

# Seed Cargo mirror + clang/mold config only when absent (A2/A6)
if [ ! -f /data/cargo/config.toml ]; then
  cat > /data/cargo/config.toml <<'CFG'
[source.crates-io]
replace-with = "ustc"

[source.ustc]
registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"

[net]
retry = 3

[target.x86_64-unknown-linux-gnu]
linker = "clang"
rustflags = ["-C", "link-arg=-fuse-ld=mold"]
CFG
fi

# Auto-enable 4G swapfile on /data when RAM <= 4.5 GiB and /data has >= 10 GiB free (A4)
if [ ! -s /proc/swaps ] || [ "$(wc -l < /proc/swaps)" -le 1 ]; then
  _mem_kb=$(awk '/MemTotal:/ {print $2}' /proc/meminfo 2>/dev/null || echo 0)
  _avail_kb=$(df -k /data 2>/dev/null | awk 'NR==2 {print $4}' || echo 0)
  if [ "$_mem_kb" -le 4800000 ] && [ "$_avail_kb" -ge 10485760 ]; then
    if [ ! -f /data/.boxd-swapfile ]; then
      fallocate -l 4G /data/.boxd-swapfile 2>/dev/null || true
      chmod 600 /data/.boxd-swapfile 2>/dev/null || true
      mkswap /data/.boxd-swapfile >/dev/null 2>&1 || rm -f /data/.boxd-swapfile
    fi
    [ -f /data/.boxd-swapfile ] && swapon /data/.boxd-swapfile >/dev/null 2>&1 || true
  fi
fi
EOF
sudo chmod 0755 "$MNT/usr/local/bin/boxd-guest-setup"

# Ensure /sbin/boxd-init invokes boxd-guest-setup right after mounting /data
if ! sudo grep -q "boxd-guest-setup" "$MNT/sbin/boxd-init"; then
  sudo sed -i '/boxd-sccache.sh/i [ -x /usr/local/bin/boxd-guest-setup ] && /usr/local/bin/boxd-guest-setup || true' "$MNT/sbin/boxd-init"
fi

# Ensure public China DNS stays intact inside L2
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'DNS'
nameserver 223.5.5.5
nameserver 119.29.29.29
DNS

sudo umount "$MNT"
echo "DEVFULL_HARDENED_V22_OK: $IMG"
