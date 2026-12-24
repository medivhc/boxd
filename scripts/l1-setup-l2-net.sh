#!/usr/bin/env bash
set -euo pipefail

# Configures L1's internal L2 MicroVM bridge (`br-boxd-l2`, 172.16.0.1/24) and nftables:
# - Blocks L2 <-> L2 lateral traffic
# - Blocks L2 -> L1 control plane ports (7420 / 2222 / 22)
# - Allows L2 -> L1 rustfs S3 cache on 172.16.0.1:9000 (read-only bucket policy),
#   L1 sccache namespace/LRU proxy on 172.16.0.1:9002, and cred proxy on 172.16.0.1:7421
# - Allows DNS (53) and established return traffic

BR="${BOXD_L2_BRIDGE:-${BOXD_BRIDGE:-br-boxd-l2}}"
GW_CIDR="${BOXD_L2_GW_CIDR:-172.16.0.1/24}"
GW_IP="${GW_CIDR%/*}"
S3_PORT="${BOXD_S3_PORT:-9000}"
BOXD_SCCACHE_PROXY_PORT="${BOXD_SCCACHE_PROXY_PORT:-9002}"
CRED_PROXY_PORT="${BOXD_CRED_PROXY_PORT:-7421}"
TCP_ALLOW_PORTS="$(printf '%s\n' "$S3_PORT" "$BOXD_SCCACHE_PROXY_PORT" "$CRED_PROXY_PORT" | awk 'NF && !seen[$0]++' | paste -sd, -)"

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
        iifname "$BR" ip daddr $GW_IP tcp dport { $TCP_ALLOW_PORTS } accept
        iifname "$BR" udp dport { 53, 67 } accept
        iifname "$BR" tcp dport 53 accept
        iifname "$BR" drop
    }

    chain forward {
        type filter hook forward priority -10; policy accept;
        # Block L2 <-> L2 lateral traffic inside the bridge
        iifname "$BR" oifname "$BR" drop
        # Block DNS-over-TLS (853)
        iifname "$BR" tcp dport 853 drop
        iifname "$BR" udp dport 853 drop
        # Block L2 -> RFC1918/LAN/IMDS/loopback directly (defense-in-depth alongside L0 guard)
        iifname "$BR" ip daddr {
            10.0.0.0/8,
            172.16.0.0/12,
            172.168.0.0/16,
            192.168.0.0/16,
            100.64.0.0/10,
            169.254.0.0/16,
            127.0.0.0/8
        } drop
    }

    chain postrouting {
        type nat hook postrouting priority 100; policy accept;
        ip saddr 172.16.0.0/24 oifname != "$BR" masquerade
    }
}
EOF

sudo nft -c -f "$RULES_FILE"
sudo nft -f "$RULES_FILE"
echo "L2_BRIDGE_READY: $BR ($GW_CIDR), S3 allowed on ${GW_IP}:${S3_PORT}, sccache proxy on ${GW_IP}:${BOXD_SCCACHE_PROXY_PORT}, cred proxy on ${GW_IP}:${CRED_PROXY_PORT}"
sudo nft list table inet boxd_l1_l2_guard
