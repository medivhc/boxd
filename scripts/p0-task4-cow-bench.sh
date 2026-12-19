#!/usr/bin/env bash
set -euo pipefail

# P0 Task 4: CoW clone latency & memory comparison (btrfs reflink vs ZFS zvol) on L1.
# Uses safe loopback sparse images so it works without re-partitioning vdb.

WORK="/var/lib/boxd/storage/p0-cow-bench"
IMG_SIZE_GIB="${BOXD_BENCH_GIB:-8}"
CLONES="${BOXD_BENCH_CLONES:-4}"

sudo mkdir -p "$WORK"/{btrfs-mnt,zfs}

cleanup() {
  sudo umount "$WORK/btrfs-mnt" 2>/dev/null || true
  if command -v zpool >/dev/null 2>&1 && zpool list boxdbench >/dev/null 2>&1; then
    sudo zpool destroy boxdbench || true
  fi
  sudo rm -rf "$WORK"
}
trap cleanup EXIT

echo "=== Host L1 baseline memory ==="
free -m

echo "=== 1. btrfs reflink benchmark (${IMG_SIZE_GIB}G sparse loop, ${CLONES} clones) ==="
BTRFS_IMG="$WORK/btrfs.img"
sudo truncate -s "${IMG_SIZE_GIB}G" "$BTRFS_IMG"
sudo mkfs.btrfs -q -f "$BTRFS_IMG" >/dev/null
sudo mount -o loop,noatime,compress=zstd:1 "$BTRFS_IMG" "$WORK/btrfs-mnt"
sudo truncate -s 2G "$WORK/btrfs-mnt/base.ext4"
sudo mkfs.ext4 -F -q "$WORK/btrfs-mnt/base.ext4"
# Write 256 MiB deterministic payload inside mounted base? Quick sparse+dd fill instead.
sudo dd if=/dev/urandom of="$WORK/btrfs-mnt/base.ext4" bs=1M count=256 conv=notrunc status=none

t0="$(date +%s%3N)"
for i in $(seq 1 "$CLONES"); do
  sudo cp --reflink=always "$WORK/btrfs-mnt/base.ext4" "$WORK/btrfs-mnt/clone-${i}.ext4"
done
t1="$(date +%s%3N)"
echo "btrfs ${CLONES}x reflink clone time: $((t1 - t0)) ms"
free -m | head -n 2
sudo umount "$WORK/btrfs-mnt"

if command -v zpool >/dev/null 2>&1 && modprobe zfs 2>/dev/null; then
  echo "=== 2. ZFS zvol benchmark (${IMG_SIZE_GIB}G sparse loop, ${CLONES} clones) ==="
  ZFS_IMG="$WORK/zfs.img"
  sudo truncate -s "${IMG_SIZE_GIB}G" "$ZFS_IMG"
  sudo zpool create -f -o ashift=12 boxdbench "$ZFS_IMG"
  sudo zfs create -s -V 2G -o volblocksize=4K -o compression=lz4 -o sync=disabled boxdbench/base
  udevadm settle || sleep 1
  sudo dd if=/dev/urandom of=/dev/zvol/boxdbench/base bs=1M count=256 status=none
  sudo zfs snapshot boxdbench/base@snap0

  t0="$(date +%s%3N)"
  for i in $(seq 1 "$CLONES"); do
    sudo zfs clone -o sync=disabled boxdbench/base@snap0 "boxdbench/clone-${i}"
  done
  t1="$(date +%s%3N)"
  echo "ZFS ${CLONES}x zvol clone time: $((t1 - t0)) ms"
  free -m | head -n 2
  sudo zpool destroy boxdbench
else
  echo "ZFS kernel module unavailable in L1; btrfs reflink is the ready default."
fi
echo "=== P0 Task 4 benchmark complete ==="
