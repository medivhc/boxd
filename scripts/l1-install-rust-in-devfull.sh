#!/usr/bin/env bash
set -euo pipefail

# Adds Rust toolchain (`rustup` + `stable` + `clippy` + `rustfmt`) into `dev-full-v1.ext4`
# using China mirror `https://rsproxy.cn` (direct, no proxy).
# Installs globally under `/opt/rustup` and `/opt/cargo` so any user in L2 shares one toolchain.

IMG="${BOXD_DEV_ROOTFS:-/var/lib/boxd/images/dev-full-v1.ext4}"
[[ -f "$IMG" ]] || { echo "Missing $IMG"; exit 1; }

MNT="$(mktemp -d /var/lib/boxd/storage/devfull-rust.XXXXXX)"
cleanup() {
  sudo umount "$MNT/proc" "$MNT/sys" "$MNT/dev" "$MNT" 2>/dev/null || true
  rmdir "$MNT" 2>/dev/null || true
}
trap cleanup EXIT

sudo mount -o loop "$IMG" "$MNT"
sudo mount -t proc proc "$MNT/proc"
sudo mount -t sysfs sysfs "$MNT/sys"
sudo mount --bind /dev "$MNT/dev"

# Ensure DNS works inside chroot
if [[ -f /etc/resolv.conf ]]; then
  sudo cp -L /etc/resolv.conf "$MNT/etc/resolv.conf"
fi

sudo chroot "$MNT" /bin/bash -lc '
set -euo pipefail
export RUSTUP_DIST_SERVER="https://rsproxy.cn"
export RUSTUP_UPDATE_ROOT="https://rsproxy.cn/rustup"
export RUSTUP_HOME="/opt/rustup"
export CARGO_HOME="/opt/cargo"
export PATH="/opt/cargo/bin:$PATH"
mkdir -p "$RUSTUP_HOME" "$CARGO_HOME"

if [[ ! -x /opt/cargo/bin/rustc ]]; then
  curl --proto "=https" --tlsv1.2 -sSf https://rsproxy.cn/rustup-init.sh \
    | sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable
  rustup component add clippy rustfmt
fi
rustc --version
cargo --version
'

sudo tee "$MNT/etc/profile.d/boxd-rust.sh" >/dev/null <<'EOF'
export RUSTUP_HOME=/opt/rustup
export CARGO_HOME=/opt/cargo
export PATH="/opt/cargo/bin:$PATH"
EOF

# Ensure boxd-init loads boxd-rust.sh too
if ! sudo grep -q "boxd-rust.sh" "$MNT/sbin/boxd-init"; then
  sudo sed -i '/boxd-sccache.sh/a [ -f /etc/profile.d/boxd-rust.sh ] && . /etc/profile.d/boxd-rust.sh' "$MNT/sbin/boxd-init"
fi

# Restore public China DNS for L2 MicroVMs (avoid leaving L1 systemd-resolved 127.0.0.53 stub).
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'EOF'
nameserver 223.5.5.5
nameserver 119.29.29.29
EOF

sudo umount "$MNT/proc" "$MNT/sys" "$MNT/dev" "$MNT"
du -sh "$IMG"
echo "RUST_IN_DEVFULL_READY: $IMG"
