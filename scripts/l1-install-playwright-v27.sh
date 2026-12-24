#!/usr/bin/env bash
set -euo pipefail

# v2.7 UI automation layer for dev-full-v1.ext4 (solves section 6 #1: playwright-core + Chromium):
# - Installs `playwright-core` under /opt/playwright (global NODE_PATH)
# - Installs Chromium headless shell + minimal system runtime libraries via China mirrors
# - Exports NODE_PATH, PLAYWRIGHT_BROWSERS_PATH, PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH
# - Preserves AliDNS (223.5.5.5 / 119.29.29.29) and /root/.ssh/authorized_keys intact

IMG="${BOXD_DEV_ROOTFS:-/var/lib/boxd/images/dev-full-v1.ext4}"
[[ -f "$IMG" ]] || { echo "Missing $IMG"; exit 1; }

ACTIVE="$(curl -fsS http://127.0.0.1:7420/v1/stats 2>/dev/null | python3 -c 'import sys,json; print(json.load(sys.stdin)["active_microvms"])' || echo "0")"
if [[ "$ACTIVE" != "0" ]]; then
  echo "ABORT: active_microvms=$ACTIVE (stop/suspend running VMs first)"
  exit 1
fi

MNT="$(mktemp -d /var/lib/boxd/storage/pw-v27.XXXXXX)"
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

# Upgrade Node.js to v22 LTS via npmmirror (playwright-core requires Node >= 20)
sudo chroot "$MNT" env DEBIAN_FRONTEND=noninteractive sh -c '
  set -eu
  NODE_CUR="$(node -v 2>/dev/null || echo v0)"
  NODE_MAJ="$(echo "$NODE_CUR" | sed -E "s/^v([0-9]+).*/\1/")"
  if [ "${NODE_MAJ:-0}" -lt 20 ]; then
    BASE="https://npmmirror.com/mirrors/node/latest-v22.x"
    TAR="$(curl -fsSL "$BASE/SHASUMS256.txt" | awk "/linux-x64\.tar\.gz$/{print \$2; exit}")"
    echo "Installing Node.js $TAR from npmmirror..."
    curl -fsSL "$BASE/$TAR" -o /tmp/node22.tar.gz
    tar -xzf /tmp/node22.tar.gz -C /usr/local --strip-components=1
    rm -f /tmp/node22.tar.gz
  fi
  node -v
  npm -v
'

# Install playwright-core + chromium-headless-shell into /opt/playwright using npmmirror
sudo mkdir -p "$MNT/opt/playwright" "$MNT/opt/pw-browsers"
sudo chroot "$MNT" env \
  DEBIAN_FRONTEND=noninteractive \
  NPM_CONFIG_REGISTRY=https://registry.npmmirror.com \
  PLAYWRIGHT_BROWSERS_PATH=/opt/pw-browsers \
  PLAYWRIGHT_DOWNLOAD_HOST=https://npmmirror.com/mirrors/playwright \
  sh -c '
    set -eu
    cd /opt/playwright
    [ -f package.json ] || npm init -y >/dev/null 2>&1
    npm install --no-audit --no-fund playwright-core
    ./node_modules/.bin/playwright-core install chromium-headless-shell
    # Install shared library deps via Ubuntu 24.04 apt (TUNA mirror)
    apt-get update -o Acquire::Retries=3
    apt-get install -y --no-install-recommends \
      libnspr4 libnss3 libatk1.0-0t64 libatk-bridge2.0-0t64 libcups2t64 \
      libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 \
      libgbm1 libasound2t64 libpango-1.0-0 libcairo2 libglib2.0-0t64 \
      fonts-liberation fonts-dejavu-core
    apt-get clean
    rm -rf /var/lib/apt/lists/*
  '

CHROME_BIN="$(sudo chroot "$MNT" sh -c 'find /opt/pw-browsers -type f \( -name chrome-headless-shell -o -name chrome \) | head -n 1')"
echo "CHROME_BIN=$CHROME_BIN"
[[ -n "$CHROME_BIN" ]] || { echo "ERROR: chromium binary not found"; exit 1; }

sudo tee "$MNT/etc/profile.d/boxd-playwright.sh" >/dev/null <<EOF
export PLAYWRIGHT_BROWSERS_PATH=/opt/pw-browsers
export PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH=$CHROME_BIN
export NODE_PATH=/opt/playwright/node_modules\${NODE_PATH:+:\$NODE_PATH}
EOF

# Source boxd-playwright.sh in /sbin/boxd-init so guest exec sees vars directly
if ! sudo grep -q "boxd-playwright.sh" "$MNT/sbin/boxd-init"; then
  sudo sed -i '/boxd-rust.sh/a [ -f /etc/profile.d/boxd-playwright.sh ] && . /etc/profile.d/boxd-playwright.sh' "$MNT/sbin/boxd-init"
fi

# Always re-verify AliDNS before unmount
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'DNS'
nameserver 223.5.5.5
nameserver 119.29.29.29
DNS

echo "authorized_keys lines: $(sudo wc -l "$MNT/root/.ssh/authorized_keys" | awk '{print $1}')"
echo "PLAYWRIGHT_V27_OK: $IMG ($CHROME_BIN)"
