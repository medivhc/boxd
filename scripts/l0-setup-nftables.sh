#!/usr/bin/env bash
set -euo pipefail

# L0 dual-stack nftables guard for boxd_l0_guard (proxy-aware for China networks).
# Blocks all L1 -> LAN / RFC1918 / CGNAT / Link-Local / IMDS / IPv6 ULA / DoT 853 traffic,
# while optionally allowing ONLY the single configured HTTP proxy IP:PORT (e.g. 10.144.144.3:7897).

BRIDGE="${BOXD_BRIDGE:-virbr-boxd}"
ALLOW_PROXY_IP="${BOXD_ALLOW_PROXY_IP:-}"
ALLOW_PROXY_PORT="${BOXD_ALLOW_PROXY_PORT:-7897}"

PROXY_RULE=""
if [[ -n "$ALLOW_PROXY_IP" ]]; then
  PROXY_RULE="        iifname \"$BRIDGE\" ip daddr $ALLOW_PROXY_IP tcp dport $ALLOW_PROXY_PORT accept"
fi

RULES_FILE="/etc/nftables.d/boxd-l0-guard.nft"
mkdir -p /etc/nftables.d

cat > "$RULES_FILE" <<EOF
table inet boxd_l0_guard
delete table inet boxd_l0_guard

table inet boxd_l0_guard {
    chain input {
        type filter hook input priority -10; policy accept;

        # Restrict L1 -> L0 traffic to ONLY DHCP, DNS, and established replies (e.g. L0->L1 SSH).
        iifname "$BRIDGE" ct state established,related accept
        iifname "$BRIDGE" udp dport { 67, 53 } accept
        iifname "$BRIDGE" tcp dport 53 accept
        iifname "$BRIDGE" drop
    }

    chain forward {
        type filter hook forward priority -10; policy accept;

        # Always allow established/related return traffic.
        iifname "$BRIDGE" ct state established,related accept

        # Optional explicit proxy allow-list for China network egress (single host:port only).
$PROXY_RULE

        # 1. Block IPv4 private/special/metadata ranges (RFC1918 + CGNAT + Link-Local/IMDS + loopback + local 172.168.0.0/16)
        iifname "$BRIDGE" ip daddr {
            10.0.0.0/8,
            172.16.0.0/12,
            172.168.0.0/16,
            192.168.0.0/16,
            100.64.0.0/10,
            169.254.0.0/16,
            127.0.0.0/8
        } drop

        # 2. Block IPv6 link-local, ULA, multicast, loopback
        iifname "$BRIDGE" ip6 daddr {
            fe80::/10,
            fc00::/7,
            ff00::/8,
            ::1/128
        } drop

        # 3. Block DNS-over-TLS (853) to prevent bypassing L1 DNS controls
        iifname "$BRIDGE" tcp dport 853 drop
        iifname "$BRIDGE" udp dport 853 drop
    }
}
EOF

nft -c -f "$RULES_FILE"
nft -f "$RULES_FILE"
echo "Applied $RULES_FILE for bridge=$BRIDGE (proxy_allow=${ALLOW_PROXY_IP:-none}:${ALLOW_PROXY_PORT})"
nft list table inet boxd_l0_guard
