#!/usr/bin/env bash
set -euo pipefail

# Extends `dev-full-v1.ext4` with Step 1.1 tools using China mirrors:
# - openssh-server (pubkey-only, disabled password auth, authorized_keys injected)
# - rustup target `wasm32-unknown-unknown` via rsproxy.cn
# - Node 22 / pnpm (via Ubuntu apt / npmmirror) — falls back cleanly if slow
# Also creates `/run/sshd` and updates `/sbin/boxd-init` to start sshd.

IMG="${BOXD_DEV_ROOTFS:-/var/lib/boxd/images/dev-full-v1.ext4}"
PUBKEY_FILE="${BOXD_L2_SSH_PUBKEY:-$HOME/.ssh/authorized_keys}"
[[ -f "$IMG" ]] || { echo "Missing $IMG"; exit 1; }

MNT="$(mktemp -d /var/lib/boxd/storage/devfull-ext.XXXXXX)"
cleanup() {
  sudo umount "$MNT/proc" "$MNT/sys" "$MNT/dev" "$MNT" 2>/dev/null || true
  rmdir "$MNT" 2>/dev/null || true
}
trap cleanup EXIT

sudo mount -o loop "$IMG" "$MNT"
sudo mount -t proc proc "$MNT/proc"
sudo mount -t sysfs sysfs "$MNT/sys"
sudo mount --bind /dev "$MNT/dev"
if [[ -f /etc/resolv.conf ]]; then
  sudo cp -L /etc/resolv.conf "$MNT/etc/resolv.conf"
fi

sudo chroot "$MNT" /bin/bash -lc '
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends openssh-server nodejs npm >/dev/null
apt-get clean
rm -rf /var/lib/apt/lists/*

mkdir -p /run/sshd /root/.ssh
chmod 0700 /root/.ssh
ssh-keygen -A >/dev/null 2>&1 || true

# Configure pnpm via China npmmirror if npm works
npm config set registry https://registry.npmmirror.com/ >/dev/null 2>&1 || true
npm install -g pnpm --silent >/dev/null 2>&1 || true

# Add wasm32-unknown-unknown target via rsproxy.cn
export RUSTUP_DIST_SERVER="https://rsproxy.cn"
export RUSTUP_UPDATE_ROOT="https://rsproxy.cn/rustup"
export RUSTUP_HOME="/opt/rustup"
export CARGO_HOME="/opt/cargo"
export PATH="/opt/cargo/bin:$PATH"
rustup target add wasm32-unknown-unknown >/dev/null 2>&1 || true

echo "INSTALLED_VERSIONS:"
sshd -V 2>&1 | head -n 1 || true
node -v || true
pnpm -v || true
rustup target list --installed || true
'

# Inject authorized_keys from L1 boxd user (L0's id_ed25519.pub!)
if [[ -f "$PUBKEY_FILE" ]]; then
  sudo install -m 0600 "$PUBKEY_FILE" "$MNT/root/.ssh/authorized_keys"
fi

# Pubkey-only hardened sshd config
sudo mkdir -p "$MNT/etc/ssh/sshd_config.d"
sudo tee "$MNT/etc/ssh/sshd_config.d/90-boxd.conf" >/dev/null <<'EOF'
PermitRootLogin prohibit-password
PasswordAuthentication no
PubkeyAuthentication yes
AuthorizedKeysFile .ssh/authorized_keys
X11Forwarding no
PrintMotd no
EOF

# Ensure boxd-init starts sshd if present
if ! sudo grep -q "/usr/sbin/sshd" "$MNT/sbin/boxd-init"; then
  sudo sed -i '/exec \/usr\/local\/bin\/boxd-guest/i [ -x /usr/sbin/sshd ] && { mkdir -p /run/sshd; /usr/sbin/sshd; }' "$MNT/sbin/boxd-init"
fi

# Restore public China DNS for L2 MicroVMs (avoid leaving L1 systemd-resolved 127.0.0.53 stub).
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'EOF'
nameserver 223.5.5.5
nameserver 119.29.29.29
EOF

sudo umount "$MNT/proc" "$MNT/sys" "$MNT/dev" "$MNT"
du -sh "$IMG"
echo "DEV_FULL_EXTENDED_OK: $IMG"
