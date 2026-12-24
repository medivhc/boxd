#!/usr/bin/env bash
set -euo pipefail

# v2.6 hardening for dev-full-v1.ext4 (addresses section 6 #2 & section 2 #3a/b):
# 1. Install lightweight network/syscall debugging tools: tcpdump, iproute2 (ip, ss), strace
# 2. Write /etc/gitconfig (safe.directory=*, HTTP lowSpeedLimit/lowSpeedTime, autocrlf=false)
# 3. Export default SCCACHE_S3_KEY_PREFIX only when unset (matches live rustfs warmup prefix)
# 4. Preserve AliDNS (223.5.5.5 / 119.29.29.29) and /root/.ssh/authorized_keys intact

IMG="${BOXD_DEV_ROOTFS:-/var/lib/boxd/images/dev-full-v1.ext4}"
[[ -f "$IMG" ]] || { echo "Missing $IMG"; exit 1; }

# Refuse to mutate rootfs while active Firecracker MicroVMs are running.
ACTIVE="$(curl -fsS http://127.0.0.1:7420/v1/stats 2>/dev/null | python3 -c 'import sys,json; print(json.load(sys.stdin)["active_microvms"])' || echo "0")"
if [[ "$ACTIVE" != "0" ]]; then
  echo "ABORT: active_microvms=$ACTIVE (stop/suspend running VMs first)"
  exit 1
fi

MNT="$(mktemp -d /var/lib/boxd/storage/harden-v26.XXXXXX)"
cleanup() {
  sudo umount "$MNT/dev/pts" 2>/dev/null || true
  sudo umount "$MNT/dev" 2>/dev/null || true
  sudo umount "$MNT/proc" 2>/dev/null || true
  sudo umount "$MNT/sys" 2>/dev/null || true
  sync || true
  sudo umount "$MNT" 2>/dev/null || true
  rmdir "$MNT" 2>/dev/null || true
}
trap cleanup EXIT

sudo mount -o loop "$IMG" "$MNT"
sudo mount --bind /dev "$MNT/dev"
sudo mount --bind /dev/pts "$MNT/dev/pts"
sudo mount --bind /proc "$MNT/proc"
sudo mount --bind /sys "$MNT/sys"

# Ensure DNS works inside chroot during apt-get
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'DNS'
nameserver 223.5.5.5
nameserver 119.29.29.29
DNS

# Install tcpdump, iproute2 (ip/ss), strace cleanly (non-interactive, no recommends)
sudo chroot "$MNT" env DEBIAN_FRONTEND=noninteractive apt-get update -o Acquire::Retries=3
sudo chroot "$MNT" env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends tcpdump iproute2 strace
sudo chroot "$MNT" apt-get clean
sudo rm -rf "$MNT/var/lib/apt/lists/"*

# Write global /etc/gitconfig (avoids dubious ownership & hanging git HTTP transfers)
sudo tee "$MNT/etc/gitconfig" >/dev/null <<'CFG'
[safe]
	directory = *
[core]
	autocrlf = false
[http]
	lowSpeedLimit = 1000
	lowSpeedTime = 60
	postBuffer = 524288000
[init]
	defaultBranch = main
CFG

# Add default SCCACHE_S3_KEY_PREFIX only if not already set by caller
if ! sudo grep -q "SCCACHE_S3_KEY_PREFIX" "$MNT/etc/profile.d/boxd-sccache.sh" 2>/dev/null; then
  sudo tee -a "$MNT/etc/profile.d/boxd-sccache.sh" >/dev/null <<'EOF'
export SCCACHE_S3_KEY_PREFIX="${SCCACHE_S3_KEY_PREFIX:-medivhc-nexus-next/}"
EOF
fi

# Always re-verify AliDNS before unmount
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'DNS'
nameserver 223.5.5.5
nameserver 119.29.29.29
DNS

# Confirm tools + SSH keys intact
for b in tcpdump ip ss strace; do
  sudo chroot "$MNT" which "$b"
done
echo "authorized_keys lines: $(sudo wc -l "$MNT/root/.ssh/authorized_keys" | awk '{print $1}')"
echo "DEVFULL_HARDENED_V26_OK: $IMG"
