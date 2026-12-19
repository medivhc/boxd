#!/usr/bin/env bash
set -euo pipefail

# P0 Task 2: Nested KVM + Firecracker v1.19+ 20x cold start smoke test inside L1.
# Uses official Firecracker CI kernel + minimal ext4 rootfs (cached under /var/lib/boxd).

RUNS="${BOXD_FC_RUNS:-20}"
FC_BIN="${BOXD_FC_BIN:-/usr/local/bin/firecracker}"
BASE_DIR="/var/lib/boxd"
KERNEL="$BASE_DIR/kernels/vmlinux-fc-x86_64"
ROOTFS="$BASE_DIR/images/ubuntu-fc-smoke.ext4"

if [[ -f /etc/profile.d/boxd-proxy.sh ]]; then
  source /etc/profile.d/boxd-proxy.sh
fi

mkdir -p "$BASE_DIR/kernels" "$BASE_DIR/images" /run/boxd/vms

# Fetch Firecracker quickstart kernel + minimal ext4 rootfs if not cached.
if [[ ! -f "$KERNEL" || ! -f "$ROOTFS" ]]; then
  KURL="https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.15/x86_64/vmlinux-6.1.155"
  echo "Kernel URL (direct): $KURL"
  [[ -f "$KERNEL" ]] || curl -fSL --noproxy '*' -o "$KERNEL" "$KURL"
  if [[ ! -f "$ROOTFS" ]]; then
    echo "Building minimal 64M busybox-static ext4 smoke rootfs from Tsinghua mirror..."
    sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq busybox-static >/dev/null
    TMP_ROOT="$(mktemp -d)"
    mkdir -p "$TMP_ROOT"/{bin,sbin,dev,proc,sys,tmp,run,etc}
    cp /bin/busybox "$TMP_ROOT/bin/busybox"
    ln -s busybox "$TMP_ROOT/bin/sh"
    cat > "$TMP_ROOT/sbin/init" <<'INIT'
#!/bin/sh
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
echo "BOXD_SMOKE_INIT_READY"
exec /bin/sh
INIT
    chmod +x "$TMP_ROOT/sbin/init"
    truncate -s 64M "$ROOTFS"
    mkfs.ext4 -F -q -d "$TMP_ROOT" "$ROOTFS"
    rm -rf "$TMP_ROOT"
  fi
fi

echo "=== Firecracker version ==="
"$FC_BIN" --version | head -n 1

ok=0
fail=0
times_ms=()

for i in $(seq 1 "$RUNS"); do
  VM_DIR="/run/boxd/vms/smoke-$i"
  rm -rf "$VM_DIR"
  mkdir -p "$VM_DIR"
  API_SOCK="$VM_DIR/api.sock"
  VSOCK_UDS="$VM_DIR/vsock.sock"
  CFG="$VM_DIR/config.json"

  cat > "$CFG" <<EOF
{
  "boot-source": {
    "kernel_image_path": "$KERNEL",
    "boot_args": "console=ttyS0 reboot=k panic=1 pci=off"
  },
  "drives": [
    {
      "drive_id": "rootfs",
      "path_on_host": "$ROOTFS",
      "is_root_device": true,
      "is_read_only": true
    }
  ],
  "machine-config": {
    "vcpu_count": 2,
    "mem_size_mib": 256,
    "smt": false
  },
  "vsock": {
    "guest_cid": $((1000 + i)),
    "uds_path": "$VSOCK_UDS"
  }
}
EOF

  t0="$(date +%s%3N)"
  "$FC_BIN" --api-sock "$API_SOCK" --config-file "$CFG" --no-api >"$VM_DIR/console.log" 2>&1 &
  FC_PID=$!

  booted=0
  for _ in $(seq 1 100); do
    if [[ -S "$VSOCK_UDS" ]] && grep -qF "BOXD_SMOKE_INIT_READY" "$VM_DIR/console.log" 2>/dev/null; then
      booted=1
      break
    fi
    if ! kill -0 "$FC_PID" 2>/dev/null; then
      break
    fi
    sleep 0.05
  done

  t1="$(date +%s%3N)"
  dt=$((t1 - t0))
  kill "$FC_PID" 2>/dev/null || true
  wait "$FC_PID" 2>/dev/null || true

  if [[ "$booted" -eq 1 ]] && ! grep -qE "KVM_EXIT_FAIL_ENTRY|panicked" "$VM_DIR/console.log"; then
    ok=$((ok + 1))
    times_ms+=("$dt")
    echo "run $i/$RUNS: PASS (${dt}ms)"
  else
    fail=$((fail + 1))
    echo "run $i/$RUNS: FAIL (${dt}ms)"
    tail -n 10 "$VM_DIR/console.log" || true
  fi
  rm -rf "$VM_DIR"
done

echo "=== Summary: $ok/$RUNS passed, $fail failed ==="
if [[ "${#times_ms[@]}" -gt 0 ]]; then
  printf "%s\n" "${times_ms[@]}" | sort -n | awk '
    { a[NR]=$1; s+=$1 }
    END {
      p50=a[int((NR+1)*0.5)]; p95=a[int(NR*0.95+0.99)];
      printf "boot latency: min=%dms p50=%dms p95=%dms max=%dms avg=%.1fms\n", a[1], p50, p95, a[NR], s/NR;
    }'
fi
[[ "$fail" -eq 0 ]]
