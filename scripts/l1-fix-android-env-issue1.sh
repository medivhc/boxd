#!/usr/bin/env bash
set -euo pipefail

# Issue #1 fix for existing `android-build-v1.ext4`:
# - Redirects ANDROID_USER_HOME=/data/.android, GRADLE_USER_HOME=/data/.gradle, TMPDIR=/data/tmp
# - Ensures /usr/local/bin/boxd-guest-setup creates those writable dirs on boot
# - Installs `file` utility via apt (TUNA mirror)
# - Preserves read-only `/`, AliDNS (223.5.5.5 / 119.29.29.29), and /root/.ssh/authorized_keys

IMG="${BOXD_ANDROID_ROOTFS:-/var/lib/boxd/images/android-build-v1.ext4}"
[[ -e "$IMG" ]] || { echo "Missing $IMG"; exit 1; }

ACTIVE="$(curl -fsS http://127.0.0.1:7420/v1/stats 2>/dev/null | python3 -c 'import sys,json; print(json.load(sys.stdin)["active_microvms"])' || echo "0")"
if [[ "$ACTIVE" != "0" ]]; then
  echo "ABORT: active_microvms=$ACTIVE (stop/suspend running VMs first)"
  exit 1
fi

MNT="$(mktemp -d /var/lib/boxd/storage/fix-android-i1.XXXXXX)"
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

sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'DNS'
nameserver 223.5.5.5
nameserver 119.29.29.29
DNS

# Install `file` command (noted in Issue #1)
sudo chroot "$MNT" env DEBIAN_FRONTEND=noninteractive sh -c '
  set -eu
  if ! command -v file >/dev/null 2>&1; then
    apt-get update -o Acquire::Retries=3
    apt-get install -y --no-install-recommends file
    apt-get clean
    rm -rf /var/lib/apt/lists/*
  fi
  file --version | head -n 1
'

# Update /etc/profile.d/boxd-android.sh with writable /data defaults
sudo tee "$MNT/etc/profile.d/boxd-android.sh" >/dev/null <<'EOF'
export JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64
export ANDROID_HOME=/opt/android-sdk
export ANDROID_SDK_ROOT=/opt/android-sdk
export ANDROID_NDK_HOME=/opt/android-ndk
export ANDROID_NDK_ROOT=/opt/android-ndk
export NDK_HOME=/opt/android-ndk
export ANDROID_USER_HOME="${ANDROID_USER_HOME:-/data/.android}"
export GRADLE_USER_HOME="${GRADLE_USER_HOME:-/data/.gradle}"
export TMPDIR="${TMPDIR:-/data/tmp}"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android28-clang
export CARGO_TARGET_AARCH64_LINUX_ANDROID_AR=/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar
export CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER=/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/x86_64-linux-android28-clang
export CARGO_TARGET_X86_64_LINUX_ANDROID_AR=/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar
export PATH="$JAVA_HOME/bin:$ANDROID_HOME/cmdline-tools/latest/bin:$ANDROID_HOME/platform-tools:$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin:$PATH"
EOF
sudo chmod 0644 "$MNT/etc/profile.d/boxd-android.sh"

# Ensure /usr/local/bin/boxd-guest-setup creates /data/.android, /data/.gradle, /data/tmp on boot
if sudo grep -q "mkdir -p /data/workspace /data/cargo" "$MNT/usr/local/bin/boxd-guest-setup" && ! sudo grep -q "/data/.android" "$MNT/usr/local/bin/boxd-guest-setup"; then
  sudo sed -i 's|mkdir -p /data/workspace /data/cargo|mkdir -p /data/workspace /data/cargo /data/.android /data/.gradle /data/tmp|' "$MNT/usr/local/bin/boxd-guest-setup"
fi

# Always re-verify AliDNS before unmount
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'DNS'
nameserver 223.5.5.5
nameserver 119.29.29.29
DNS

echo "authorized_keys lines: $(sudo wc -l "$MNT/root/.ssh/authorized_keys" | awk '{print $1}')"
echo "ANDROID_ISSUE1_FIXED_OK: $IMG"
