#!/usr/bin/env bash
set -euo pipefail

# Builds a compact 128M read-only ext4 guest rootfs containing busybox-static + boxd-guest
# + its required runtime shared libraries + /sbin/boxd-init (mounts /data and tmpfs /run/secrets).

OUT="${BOXD_ROOTFS_OUT:-/var/lib/boxd/images/boxd-guest-rootfs.ext4}"
GUEST_BIN="${BOXD_GUEST_BIN:-/usr/local/bin/boxd-guest}"
SIZE="${BOXD_ROOTFS_SIZE:-128M}"

[[ -x "$GUEST_BIN" ]] || { echo "Missing $GUEST_BIN"; exit 1; }

if ! command -v busybox >/dev/null 2>&1; then
  sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq busybox-static >/dev/null
fi

TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' EXIT

mkdir -p "$TMP_ROOT"/{bin,sbin,usr/local/bin,lib/x86_64-linux-gnu,lib64,dev,proc,sys,tmp,run/secrets,data,etc}
cp /bin/busybox "$TMP_ROOT/bin/busybox"
# Symlink essential busybox applets so bash-style /bin/sh scripts work cleanly
for app in sh ls cat grep mount umount mkdir chmod chown stat rm echo sleep uname id pwd env touch head tail; do
  ln -sf busybox "$TMP_ROOT/bin/$app"
done
# Boxd-guest spawns `bash -lc ...`; provide /bin/bash -> busybox sh in minimal smoke image
ln -sf busybox "$TMP_ROOT/bin/bash"

cp "$GUEST_BIN" "$TMP_ROOT/usr/local/bin/boxd-guest"
chmod 0755 "$TMP_ROOT/usr/local/bin/boxd-guest"

# Copy dynamic shared libraries required by boxd-guest
while read -r lib; do
  [[ -f "$lib" ]] || continue
  if [[ "$lib" == /lib64/* ]]; then
    cp -L "$lib" "$TMP_ROOT/lib64/"
  else
    cp -L "$lib" "$TMP_ROOT/lib/x86_64-linux-gnu/"
  fi
done < <(ldd "$GUEST_BIN" | grep -oE '/[^ ]+\.so[^ ]*')

cat > "$TMP_ROOT/sbin/boxd-init" <<'INIT'
#!/bin/sh
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
/bin/busybox mkdir -p /data /run/secrets /tmp
/bin/busybox mount -t tmpfs -o size=4M,mode=0700 tmpfs /run/secrets
if [ -b /dev/vdb ]; then
  /bin/busybox mount -t ext4 -o noatime,commit=60 /dev/vdb /data || echo "WARN: failed to mount /dev/vdb"
fi
export PATH=/usr/local/bin:/bin:/sbin
export BOXD_GUEST_LISTEN=vsock:5000
export RUST_LOG=info
echo "BOXD_GUEST_BOOTING"
exec /usr/local/bin/boxd-guest
INIT
chmod 0755 "$TMP_ROOT/sbin/boxd-init"

mkdir -p "$(dirname "$OUT")"
rm -f "$OUT"
truncate -s "$SIZE" "$OUT"
mkfs.ext4 -F -q -d "$TMP_ROOT" "$OUT"
ls -lh "$OUT"
echo "GUEST_ROOTFS_READY: $OUT"
