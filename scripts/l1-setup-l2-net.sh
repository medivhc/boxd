#!/usr/bin/env bash
set -euo pipefail

# Configures L1's internal L2 MicroVM bridge (`br-boxd-l2`, 172.16.0.1/24) and nftables:
# - Blocks L2 <-> L2 lateral traffic
# - Blocks L2 -> L1 control plane ports (7420 / 2222 / 22)
# - Allows L2 -> L1 rustfs S3 cache ONLY on 172.16.0.1:9000 (read-only bucket policy)
# - Allows DNS (53) and established return traffic

BR="${BOXD_L2_BRIDGE:-br-boxd-l2}"
GW_CIDR="${BOXD_L2_GW_CIDR:-172.16.0.1/24}"
GW_IP="${GW_CIDR%/*}"
S3_PORT="${BOXD_S3_PORT:-9000}"

if ! ip link show "$BR" >/dev/null 2>&1; then
  sudo ip link add name "$BR" type bridge
fi
if ! ip addr show dev "$BR" | grep -qF "$GW_IP"; then
  sudo ip addr add "$GW_CIDR" dev "$BR"
fi
sudo ip link set dev "$BR" up
sudo sysctl -qw net.ipv4.ip_forward=1

RULES_FILE="/etc/nftables.d/boxd-l1-l2-guard.nft"
sudo mkdir -p /etc/nftables.d
sudo tee "$RULES_FILE" >/dev/null <<EOF
table inet boxd_l1_l2_guard
delete table inet boxd_l1_l2_guard

table inet boxd_l1_l2_guard {
    chain input {
        type filter hook input priority -10; policy accept;
        iifname "$BR" ct state established,related accept
        iifname "$BR" ip daddr $GW_IP tcp dport $S3_PORT accept
        iifname "$BR" udp dport { 53, 67 } accept
        iifname "$BR" tcp dport 53 accept
        iifname "$BR" drop
    }

    chain forward {
        type filter hook forward priority -10; policy accept;
        # Block L2 <-> L2 lateral traffic inside the bridge
        iifname "$BR" oifname "$BR" drop
        iifname "$BR" tcp dport 853 drop
        iifname "$BR" udp dport 853 drop
    }
}
EOF

sudo nft -c -f "$RULES_FILE"
sudo nft -f "$RULES_FILE"
echo "L2_BRIDGE_READY: $BR ($GW_CIDR), S3 allowed on ${GW_IP}:${S3_PORT}"
sudo nft list table inet boxd_l1_l2_guard
