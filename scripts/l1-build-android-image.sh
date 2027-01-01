#!/usr/bin/env bash
set -euo pipefail

# Builds `android-build-v1.ext4` derived from `dev-full-v1.ext4` using China mirrors:
# - Copies `BOXD_DEV_ROOTFS` sparsely to `BOXD_ANDROID_BACKING` (under /var/lib/boxd/storage/images/)
#   and maintains symlink `/var/lib/boxd/images/android-build-v1.ext4` -> backing file.
# - Resizes ext4 image to `BOXD_ANDROID_ROOTFS_SIZE` (default 16G).
# - Installs OpenJDK 17 (`openjdk-17-jdk-headless`), Android SDK (`cmdline-tools/latest`,
#   `platform-tools`, `build-tools;34.0.0`, `platforms;android-34`), NDK `27.2.12479018`
#   (`/opt/android-ndk` symlink), Rust Android targets + `cargo-ndk`.
# - Writes `/etc/profile.d/boxd-android.sh`, updates `/etc/profile.d/boxd-sccache.sh`,
#   `/sbin/boxd-init`, and `/usr/local/bin/boxd-guest-setup`.
# - Preserves `/root/.ssh/authorized_keys` and AliDNS (`223.5.5.5` / `119.29.29.29`).
# - Never mutates `BOXD_DEV_ROOTFS` or touches running/paused MicroVMs.

SRC_IMG="${BOXD_DEV_ROOTFS:-/var/lib/boxd/images/dev-full-v1.ext4}"
OUT_BACKING="${BOXD_ANDROID_BACKING:-/var/lib/boxd/storage/images/android-build-v1.ext4}"
OUT_LINK="${BOXD_ANDROID_ROOTFS:-/var/lib/boxd/images/android-build-v1.ext4}"
SIZE="${BOXD_ANDROID_ROOTFS_SIZE:-16G}"
APT_MIRROR="${BOXD_APT_MIRROR:-https://mirrors.tuna.tsinghua.edu.cn/ubuntu}"

ANDROID_SDK_DIR="/opt/android-sdk"
ANDROID_NDK_VERSION="${BOXD_ANDROID_NDK_VERSION:-27.2.12479018}"
ANDROID_BUILD_TOOLS="${BOXD_ANDROID_BUILD_TOOLS:-34.0.0}"
ANDROID_PLATFORM="${BOXD_ANDROID_PLATFORM:-android-34}"
ANDROID_CMDLINE_URL="${ANDROID_CMDLINE_URL:-}"
ANDROID_SDK_PROXY="${ANDROID_SDK_PROXY:-}"
ANDROID_SDK_NO_HTTPS="${ANDROID_SDK_NO_HTTPS:-0}"

[[ -f "$SRC_IMG" ]] || { echo "Missing source rootfs: $SRC_IMG" >&2; exit 1; }

OUT_BACKING_DIR="$(dirname "$OUT_BACKING")"
OUT_LINK_DIR="$(dirname "$OUT_LINK")"
sudo mkdir -p "$OUT_BACKING_DIR" "$OUT_LINK_DIR"

STAGE="${OUT_BACKING}.staging.$$"
MNT="$(sudo mktemp -d "${OUT_BACKING_DIR}/android-build.XXXXXX")"

cleanup() {
  set +e
  sudo umount "$MNT/dev/pts" 2>/dev/null || true
  sudo umount "$MNT/dev" 2>/dev/null || { sleep 1; sudo umount "$MNT/dev" 2>/dev/null || sudo umount -l "$MNT/dev" 2>/dev/null || true; }
  sudo umount "$MNT/proc" 2>/dev/null || true
  sudo umount "$MNT/sys" 2>/dev/null || true
  sync || true
  sudo umount "$MNT" 2>/dev/null || true
  sudo rmdir "$MNT" 2>/dev/null || true
  if [[ -e "$STAGE" ]]; then
    sudo rm -f "$STAGE" 2>/dev/null || true
  fi
}
trap cleanup EXIT

echo "=== 1. Sparse copy & resize ($SRC_IMG -> $OUT_BACKING, $SIZE) ==="
sudo cp --sparse=always "$SRC_IMG" "$STAGE"
sudo truncate -s "$SIZE" "$STAGE"
e2fsck_rc=0
sudo e2fsck -f -y "$STAGE" || e2fsck_rc=$?
if [[ "$e2fsck_rc" -gt 1 ]]; then
  echo "e2fsck failed with exit code $e2fsck_rc" >&2
  exit "$e2fsck_rc"
fi
sudo resize2fs "$STAGE"

echo "=== 2. Mount staging image ==="
sudo mount -o loop "$STAGE" "$MNT"
sudo mount --bind /dev "$MNT/dev"
sudo mount --bind /dev/pts "$MNT/dev/pts"
sudo mount -t proc proc "$MNT/proc"
sudo mount -t sysfs sysfs "$MNT/sys"

# Ensure AliDNS works inside chroot
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'DNS'
nameserver 223.5.5.5
nameserver 119.29.29.29
DNS

# Ensure TUNA Ubuntu noble APT mirror is configured
sudo tee "$MNT/etc/apt/sources.list" >/dev/null <<EOF
deb $APT_MIRROR noble main restricted universe multiverse
deb $APT_MIRROR noble-updates main restricted universe multiverse
deb $APT_MIRROR noble-security main restricted universe multiverse
EOF

echo "=== 3. Install OpenJDK 17 & build utilities ==="
sudo chroot "$MNT" env DEBIAN_FRONTEND=noninteractive /bin/bash -lc '
set -euo pipefail
apt-get update -o Acquire::Retries=3 -qq
apt-get install -y -qq --no-install-recommends \
  openjdk-17-jdk-headless unzip wget curl ca-certificates
'

echo "=== 4. Install Android cmdline-tools, SDK & NDK ($ANDROID_NDK_VERSION) ==="
sudo chroot "$MNT" env \
  DEBIAN_FRONTEND=noninteractive \
  JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64 \
  ANDROID_HOME="$ANDROID_SDK_DIR" \
  ANDROID_SDK_ROOT="$ANDROID_SDK_DIR" \
  ANDROID_CMDLINE_URL="$ANDROID_CMDLINE_URL" \
  ANDROID_SDK_PROXY="$ANDROID_SDK_PROXY" \
  ANDROID_SDK_NO_HTTPS="$ANDROID_SDK_NO_HTTPS" \
  ANDROID_NDK_VERSION="$ANDROID_NDK_VERSION" \
  ANDROID_BUILD_TOOLS="$ANDROID_BUILD_TOOLS" \
  ANDROID_PLATFORM="$ANDROID_PLATFORM" \
  /bin/bash -lc '
set -euo pipefail

mkdir -p "$ANDROID_HOME/cmdline-tools"

if [[ ! -x "$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager" ]]; then
  URLS=()
  if [[ -n "$ANDROID_CMDLINE_URL" ]]; then
    URLS+=("$ANDROID_CMDLINE_URL")
  fi
  URLS+=(
    "https://mirrors.tuna.tsinghua.edu.cn/android/repository/commandlinetools-linux-11076708_latest.zip"
    "https://mirrors.ustc.edu.cn/android/repository/commandlinetools-linux-11076708_latest.zip"
    "https://mirrors.tuna.tsinghua.edu.cn/android/repository/commandlinetools-linux-13114758_latest.zip"
    "https://mirrors.ustc.edu.cn/android/repository/commandlinetools-linux-13114758_latest.zip"
    "https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip"
    "https://dl.google.com/android/repository/commandlinetools-linux-13114758_latest.zip"
  )

  rm -f /tmp/cmdline-tools.zip
  downloaded=0
  for url in "${URLS[@]}"; do
    echo "Trying cmdline-tools: $url"
    if curl -fsSL --retry 2 --connect-timeout 15 --max-time 300 -o /tmp/cmdline-tools.zip "$url"; then
      if unzip -tq /tmp/cmdline-tools.zip >/dev/null 2>&1; then
        downloaded=1
        break
      fi
    fi
    rm -f /tmp/cmdline-tools.zip
  done

  if [[ "$downloaded" -ne 1 ]]; then
    echo "ERROR: failed to download Android cmdline-tools from mirrors or dl.google.com" >&2
    exit 1
  fi

  rm -rf /tmp/cmdline-extract
  mkdir -p /tmp/cmdline-extract
  unzip -q /tmp/cmdline-tools.zip -d /tmp/cmdline-extract
  rm -rf "$ANDROID_HOME/cmdline-tools/latest"
  if [[ -d /tmp/cmdline-extract/cmdline-tools ]]; then
    mv /tmp/cmdline-extract/cmdline-tools "$ANDROID_HOME/cmdline-tools/latest"
  else
    mv /tmp/cmdline-extract "$ANDROID_HOME/cmdline-tools/latest"
  fi
  rm -rf /tmp/cmdline-extract /tmp/cmdline-tools.zip
fi

SDKMANAGER="$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager"
SDK_OPTS=("--sdk_root=$ANDROID_HOME")

if [[ "$ANDROID_SDK_NO_HTTPS" == "1" || "$ANDROID_SDK_NO_HTTPS" == "true" ]]; then
  SDK_OPTS+=("--no_https")
fi

if [[ -n "$ANDROID_SDK_PROXY" ]]; then
  proxy_val="$ANDROID_SDK_PROXY"
  proxy_type="http"
  if [[ "$proxy_val" == socks*://* ]]; then
    proxy_type="socks"
  fi
  proxy_hp="${proxy_val#*://}"
  proxy_hp="${proxy_hp%%/*}"
  proxy_host="${proxy_hp%:*}"
  proxy_port="${proxy_hp##*:}"
  if [[ -n "$proxy_host" && -n "$proxy_port" && "$proxy_host" != "$proxy_port" ]]; then
    SDK_OPTS+=("--proxy=$proxy_type" "--proxy_host=$proxy_host" "--proxy_port=$proxy_port")
  fi
fi

# Accept licenses non-interactively (`yes` receives SIGPIPE under pipefail, so ignore `yes` exit)
for attempt in 1 2 3; do
  if { yes || true; } | "$SDKMANAGER" "${SDK_OPTS[@]}" --licenses >/dev/null 2>&1; then
    break
  fi
  [[ "$attempt" -eq 3 ]] && { echo "ERROR: sdkmanager --licenses failed" >&2; exit 1; }
  sleep 2
done

for attempt in 1 2 3; do
  if "$SDKMANAGER" "${SDK_OPTS[@]}" \
    "platform-tools" \
    "build-tools;${ANDROID_BUILD_TOOLS}" \
    "platforms;${ANDROID_PLATFORM}" \
    "ndk;${ANDROID_NDK_VERSION}"; then
    break
  fi
  [[ "$attempt" -eq 3 ]] && { echo "ERROR: sdkmanager package install failed" >&2; exit 1; }
  echo "Retrying sdkmanager install (attempt $attempt)..."
  sleep 3
done

ln -sfn "${ANDROID_HOME}/ndk/${ANDROID_NDK_VERSION}" /opt/android-ndk
'

echo "=== 5. Install Rust Android targets & cargo-ndk (rsproxy.cn + USTC) ==="
sudo mkdir -p "$MNT/opt/cargo" "$MNT/etc/cargo"
sudo tee "$MNT/opt/cargo/config.toml" >/dev/null <<'CFG'
[source.crates-io]
replace-with = "ustc"

[source.ustc]
registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"

[net]
git-fetch-with-cli = true
retry = 3
CFG

sudo chroot "$MNT" /bin/bash -lc '
set -euo pipefail
export RUSTUP_HOME="/opt/rustup"
export CARGO_HOME="/opt/cargo"
export PATH="/opt/cargo/bin:$PATH"

RUSTUP_MIRRORS=(
  "https://rsproxy.cn|https://rsproxy.cn/rustup"
  "https://mirrors.ustc.edu.cn/rust-static|https://mirrors.ustc.edu.cn/rust-static/rustup"
  "https://mirrors.tuna.tsinghua.edu.cn/rustup|https://mirrors.tuna.tsinghua.edu.cn/rustup"
  "https://static.rust-lang.org|https://static.rust-lang.org/rustup"
)

targets_installed=0
for entry in "${RUSTUP_MIRRORS[@]}"; do
  dist_server="${entry%%|*}"
  update_root="${entry##*|}"
  for attempt in 1 2; do
    echo "Trying rustup target add via $dist_server (attempt $attempt)..."
    if RUSTUP_DIST_SERVER="$dist_server" RUSTUP_UPDATE_ROOT="$update_root" \
      rustup target add aarch64-linux-android x86_64-linux-android armv7-linux-androideabi; then
      targets_installed=1
      break 2
    fi
    sleep 2
  done
done

if [[ "$targets_installed" -ne 1 ]]; then
  echo "ERROR: failed to install Rust Android targets from all mirrors" >&2
  exit 1
fi

if [[ ! -x /opt/cargo/bin/cargo-ndk ]]; then
  export RUSTC_WRAPPER=""
  export CARGO_BUILD_RUSTC_WRAPPER=""
  ndk_installed=0
  for attempt in 1 2 3; do
    echo "Installing cargo-ndk (attempt $attempt)..."
    if cargo install --locked cargo-ndk || cargo install cargo-ndk; then
      ndk_installed=1
      break
    fi
    [[ "$attempt" -lt 3 ]] && sleep 3
  done
  if [[ "$ndk_installed" -ne 1 ]]; then
    echo "ERROR: failed to install cargo-ndk" >&2
    exit 1
  fi
fi

sccache --stop-server >/dev/null 2>&1 || true
'

echo "=== 6. Configure /etc/cargo/config.toml, /etc/profile.d/, /sbin/boxd-init & boxd-guest-setup ==="
sudo tee "$MNT/etc/cargo/config.toml" >/dev/null <<'CFG'
[build]
rustc-wrapper = "sccache"
incremental = false

[source.crates-io]
replace-with = "ustc"

[source.ustc]
registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"

[net]
git-fetch-with-cli = true
retry = 3

[target.x86_64-unknown-linux-gnu]
linker = "clang"
rustflags = [
    "-C", "link-arg=-fuse-ld=mold",
    "-C", "split-debuginfo=unpacked",
    "--remap-path-prefix=/data/workspace=.",
]

[target.aarch64-linux-android]
linker = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android28-clang"
ar = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"

[target.x86_64-linux-android]
linker = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/x86_64-linux-android28-clang"
ar = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"
CFG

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

# Allow writable per-VM /data/.boxd-sccache.env override in login/non-interactive shells
if [[ -f "$MNT/etc/profile.d/boxd-sccache.sh" ]]; then
  if ! sudo grep -q "/data/.boxd-sccache.env" "$MNT/etc/profile.d/boxd-sccache.sh"; then
    sudo tee -a "$MNT/etc/profile.d/boxd-sccache.sh" >/dev/null <<'EOF'
[ -f /data/.boxd-sccache.env ] && . /data/.boxd-sccache.env
EOF
  fi
fi

# Source /etc/profile.d/boxd-android.sh inside /sbin/boxd-init
if [[ -f "$MNT/sbin/boxd-init" ]] && ! sudo grep -q "boxd-android.sh" "$MNT/sbin/boxd-init"; then
  if sudo grep -q "boxd-rust.sh" "$MNT/sbin/boxd-init"; then
    sudo sed -i '/boxd-rust.sh/a [ -f /etc/profile.d/boxd-android.sh ] && . /etc/profile.d/boxd-android.sh' "$MNT/sbin/boxd-init"
  else
    sudo sed -i '/exec \/usr\/local\/bin\/boxd-guest/i [ -f /etc/profile.d/boxd-android.sh ] && . /etc/profile.d/boxd-android.sh' "$MNT/sbin/boxd-init"
  fi
fi

# Update /usr/local/bin/boxd-guest-setup to seed Android linker entries in /data/cargo/config.toml
sudo tee "$MNT/usr/local/bin/boxd-guest-setup" >/dev/null <<'EOF'
#!/bin/sh
set -eu
mkdir -p /data/workspace /data/cargo /data/.android /data/.gradle /data/tmp

# Seed Cargo mirror + clang/mold + Android target linkers when absent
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

[target.aarch64-linux-android]
linker = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android28-clang"
ar = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"

[target.x86_64-linux-android]
linker = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/x86_64-linux-android28-clang"
ar = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"
CFG
elif ! grep -q "aarch64-linux-android" /data/cargo/config.toml 2>/dev/null; then
  cat >> /data/cargo/config.toml <<'CFG'

[target.aarch64-linux-android]
linker = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android28-clang"
ar = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"

[target.x86_64-linux-android]
linker = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/x86_64-linux-android28-clang"
ar = "/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"
CFG
fi

# Auto-enable 4G swapfile on /data when RAM <= 4.5 GiB and /data has >= 10 GiB free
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

echo "=== 7. Clean caches, verify toolchain & preserve SSH keys / AliDNS ==="
sudo chroot "$MNT" /bin/bash -lc '
set -euo pipefail
apt-get clean
rm -rf /var/lib/apt/lists/* /tmp/* /var/tmp/* /root/.cache /opt/cargo/registry/cache /opt/cargo/registry/src
chmod 1777 /tmp /var/tmp

. /etc/profile.d/boxd-rust.sh
. /etc/profile.d/boxd-android.sh
java -version
javac -version
sdkmanager --sdk_root="$ANDROID_HOME" --version
adb --version
aarch64-linux-android28-clang --version | head -n 1
x86_64-linux-android28-clang --version | head -n 1
rustc --version
cargo ndk --version
rustup target list --installed | grep -E "aarch64-linux-android|x86_64-linux-android|armv7-linux-androideabi"
sccache --stop-server >/dev/null 2>&1 || true
'

# Force-write AliDNS before unmount
sudo tee "$MNT/etc/resolv.conf" >/dev/null <<'DNS'
nameserver 223.5.5.5
nameserver 119.29.29.29
DNS

if sudo test -f "$MNT/root/.ssh/authorized_keys"; then
  echo "authorized_keys lines: $(sudo wc -l < "$MNT/root/.ssh/authorized_keys")"
else
  echo "WARN: /root/.ssh/authorized_keys not found in image" >&2
fi

sudo umount "$MNT/dev/pts"
sudo umount "$MNT/dev" || { sleep 1; sudo umount "$MNT/dev"; }
sudo umount "$MNT/proc"
sudo umount "$MNT/sys"
sync
sudo umount "$MNT"
sudo rmdir "$MNT"

sudo mv -f "$STAGE" "$OUT_BACKING"
if [[ "$OUT_LINK" != "$OUT_BACKING" ]]; then
  sudo ln -sfn "$OUT_BACKING" "$OUT_LINK"
fi

ls -lh "$OUT_BACKING" "$OUT_LINK"
du -sh "$OUT_BACKING"
echo "ANDROID_BUILD_IMAGE_READY: $OUT_LINK -> $OUT_BACKING"
