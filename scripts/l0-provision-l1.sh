#!/usr/bin/env bash
set -euo pipefail

# Provision scaled L1 Ubuntu 24.04 bastion VM on L0 using libvirt + cloud-init.
# Defaults are tuned for a 15 GiB RAM / 16 vCPU personal L0 host (can be overridden by env vars).

VM_NAME="${BOXD_L1_NAME:-boxd-l1}"
NET_NAME="${BOXD_L1_NET:-boxd-net}"
BRIDGE_NAME="${BOXD_BRIDGE:-virbr-boxd}"
GATEWAY_IP="${BOXD_L1_GW:-192.168.133.1}"
L1_IP="${BOXD_L1_IP:-192.168.133.10}"
L1_MAC="${BOXD_L1_MAC:-52:54:00:b0:7d:10}"
VCPUS="${BOXD_L1_VCPUS:-8}"
RAM_MIB="${BOXD_L1_RAM_MIB:-6144}"
SYS_DISK_GIB="${BOXD_L1_SYS_DISK_GIB:-30}"
DATA_DISK_GIB="${BOXD_L1_DATA_DISK_GIB:-120}"
DATA_DISK_IO="${BOXD_L1_DATA_DISK_IO:-native}"
IMG_DIR="${BOXD_IMG_DIR:-/var/lib/libvirt/images/boxd}"
BASE_IMG="${BOXD_BASE_IMG:-$IMG_DIR/noble-server-cloudimg-amd64.img}"
SSH_PUBKEY_PATH="${BOXD_SSH_PUBKEY:-$HOME/.ssh/id_ed25519.pub}"
PROXY_URL="${BOXD_PROXY_URL:-http://10.144.144.3:7897}"

[[ -f "$BASE_IMG" ]] || { echo "Missing base image: $BASE_IMG"; exit 1; }
[[ -f "$SSH_PUBKEY_PATH" ]] || { echo "Missing SSH pubkey: $SSH_PUBKEY_PATH"; exit 1; }
SSH_PUBKEY="$(cat "$SSH_PUBKEY_PATH")"

mkdir -p "$IMG_DIR"

# 1. Ensure isolated libvirt network exists.
if ! virsh net-info "$NET_NAME" >/dev/null 2>&1; then
  NET_XML="$(mktemp)"
  cat > "$NET_XML" <<EOF
<network>
  <name>$NET_NAME</name>
  <forward mode='nat'/>
  <bridge name='$BRIDGE_NAME' stp='on' delay='0'/>
  <ip address='$GATEWAY_IP' netmask='255.255.255.0'>
    <dhcp>
      <range start='192.168.133.100' end='192.168.133.200'/>
      <host mac='$L1_MAC' name='$VM_NAME' ip='$L1_IP'/>
    </dhcp>
  </ip>
</network>
EOF
  virsh net-define "$NET_XML"
  rm -f "$NET_XML"
fi
if ! virsh net-info "$NET_NAME" | grep -q "Active:.*yes"; then
  virsh net-start "$NET_NAME"
fi
virsh net-autostart "$NET_NAME" >/dev/null

# 2. Prepare system disk (qcow2 backed by base) and sparse raw data disk.
SYS_DISK="$IMG_DIR/${VM_NAME}-sys.qcow2"
DATA_DISK="$IMG_DIR/${VM_NAME}-data.raw"
SEED_ISO="$IMG_DIR/${VM_NAME}-seed.iso"

if [[ ! -f "$SYS_DISK" ]]; then
  qemu-img create -f qcow2 -F qcow2 -b "$BASE_IMG" "$SYS_DISK" "${SYS_DISK_GIB}G"
fi
if [[ ! -f "$DATA_DISK" ]]; then
  # Sparse raw image: consumes only bytes written on L0 NVMe while presenting DATA_DISK_GIB to L1.
  truncate -s "${DATA_DISK_GIB}G" "$DATA_DISK"
fi

# 3. Build cloud-init seed ISO (China apt mirror + optional proxy + SSH key).
USER_DATA="$(mktemp)"
META_DATA="$(mktemp)"
cat > "$META_DATA" <<EOF
instance-id: ${VM_NAME}-01
local-hostname: ${VM_NAME}
EOF

cat > "$USER_DATA" <<EOF
#cloud-config
hostname: ${VM_NAME}
manage_etc_hosts: true
users:
  - name: boxd
    sudo: ALL=(ALL) NOPASSWD:ALL
    shell: /bin/bash
    groups: [sudo, kvm]
    ssh_authorized_keys:
      - ${SSH_PUBKEY}
ssh_pwauth: false
package_update: false
apt:
  primary:
    - arches: [default]
      uri: https://mirrors.tuna.tsinghua.edu.cn/ubuntu/
  security:
    - arches: [default]
      uri: https://mirrors.tuna.tsinghua.edu.cn/ubuntu/
write_files:
  - path: /etc/environment.d/90-boxd-proxy.conf
    permissions: '0644'
    content: |
      HTTP_PROXY=${PROXY_URL}
      HTTPS_PROXY=${PROXY_URL}
      http_proxy=${PROXY_URL}
      https_proxy=${PROXY_URL}
      NO_PROXY=localhost,127.0.0.1,::1,172.16.0.0/12,192.168.133.0/24,mirrors.tuna.tsinghua.edu.cn,mirrors.ustc.edu.cn,rsproxy.cn
      no_proxy=localhost,127.0.0.1,::1,172.16.0.0/12,192.168.133.0/24,mirrors.tuna.tsinghua.edu.cn,mirrors.ustc.edu.cn,rsproxy.cn
  - path: /etc/profile.d/boxd-proxy.sh
    permissions: '0644'
    content: |
      export HTTP_PROXY="${PROXY_URL}"
      export HTTPS_PROXY="${PROXY_URL}"
      export http_proxy="${PROXY_URL}"
      export https_proxy="${PROXY_URL}"
      export NO_PROXY="localhost,127.0.0.1,::1,172.16.0.0/12,192.168.133.0/24,mirrors.tuna.tsinghua.edu.cn,mirrors.ustc.edu.cn,rsproxy.cn"
      export no_proxy="\$NO_PROXY"
runcmd:
  - modprobe vhost_vsock || true
  - echo vhost_vsock > /etc/modules-load.d/boxd.conf
EOF

cloud-localds "$SEED_ISO" "$USER_DATA" "$META_DATA"
rm -f "$USER_DATA" "$META_DATA"
chmod 644 "$SEED_ISO" "$SYS_DISK" "$DATA_DISK"

# 4. Define and start L1 domain with host-passthrough (nested KVM) and io_uring data disk.
if ! virsh dominfo "$VM_NAME" >/dev/null 2>&1; then
  DOM_XML="$(mktemp)"
  cat > "$DOM_XML" <<EOF
<domain type='kvm'>
  <name>$VM_NAME</name>
  <memory unit='MiB'>$RAM_MIB</memory>
  <currentMemory unit='MiB'>$RAM_MIB</currentMemory>
  <vcpu placement='static'>$VCPUS</vcpu>
  <os>
    <type arch='x86_64' machine='q35'>hvm</type>
    <boot dev='hd'/>
  </os>
  <features>
    <acpi/>
    <apic/>
  </features>
  <cpu mode='host-passthrough' check='none'>
    <feature policy='require' name='vmx'/>
  </cpu>
  <clock offset='utc'>
    <timer name='rtc' tickpolicy='catchup'/>
    <timer name='pit' tickpolicy='delay'/>
    <timer name='hpet' present='no'/>
  </clock>
  <on_poweroff>destroy</on_poweroff>
  <on_reboot>restart</on_reboot>
  <on_crash>destroy</on_crash>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2' cache='writeback' discard='unmap'/>
      <source file='$SYS_DISK'/>
      <target dev='vda' bus='virtio'/>
    </disk>
    <disk type='file' device='disk'>
      <driver name='qemu' type='raw' cache='none' io='$DATA_DISK_IO' discard='unmap'/>
      <source file='$DATA_DISK'/>
      <target dev='vdb' bus='virtio'/>
    </disk>
    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source file='$SEED_ISO'/>
      <target dev='sda' bus='sata'/>
      <readonly/>
    </disk>
    <interface type='network'>
      <mac address='$L1_MAC'/>
      <source network='$NET_NAME'/>
      <model type='virtio'/>
    </interface>
    <serial type='pty'>
      <target port='0'/>
    </serial>
    <console type='pty'>
      <target type='serial' port='0'/>
    </console>
    <rng model='virtio'>
      <backend model='random'>/dev/urandom</backend>
    </rng>
  </devices>
</domain>
EOF
  virsh define "$DOM_XML"
  rm -f "$DOM_XML"
fi

if ! virsh domstate "$VM_NAME" | grep -q "running"; then
  virsh start "$VM_NAME"
fi

echo "L1 VM '$VM_NAME' is starting (${VCPUS} vCPU, ${RAM_MIB} MiB RAM, ${SYS_DISK_GIB}G sys + ${DATA_DISK_GIB}G sparse raw data)."
echo "Expected IP: $L1_IP (SSH user: boxd)"
