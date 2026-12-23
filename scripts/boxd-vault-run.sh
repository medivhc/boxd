#!/usr/bin/env bash
# Helper: run a command with boxd API/SSH forwarded through Nexus AND BOXD_API_TOKEN
# injected from Nexus Vault (never printed to stdout/stderr or written to disk).
#
# Prerequisites:
#   1. On `anchor` (management device), store the token in Nexus Vault:
#        ssh boxd@192.168.133.10 'sudo awk -F= "/^BOXD_API_TOKEN=/{print \$2}" /etc/boxd/boxd.env' \
#          | nexus vault put boxd-api-token --device boxd-l1 --device <your-client-device>
#   2. On this client device, sync Vault items once:
#        nexus vault sync
#
# Usage:
#   ./scripts/boxd-vault-run.sh -- python3 my_agent.py
#   ./scripts/boxd-vault-run.sh -- bash -lc 'curl -sS -H "Authorization: Bearer $BOXD_API_TOKEN" "$BOXD_API_URL/v1/health"'
#   NEXUS_AGENT=~/.config/nexus/boxd-dev.cred ./scripts/boxd-vault-run.sh -- ...
#
# Environment overrides:
#   BOXD_NEXUS_DEVICE  (default: boxd-l1)
#   BOXD_API_SERVICE   (default: boxd-api)
#   BOXD_SSH_SERVICE   (default: boxd-ssh)
#   BOXD_VAULT_ITEM    (default: boxd-api-token)
#   BOXD_INCLUDE_SSH   (default: 1; set 0 to forward only boxd-api)
set -euo pipefail

if [[ "${1:-}" == "--" ]]; then
  shift
fi
if [[ $# -eq 0 ]]; then
  echo "Usage: $0 [--] <command> [args...]" >&2
  echo "Example: $0 -- curl -sS -H 'Authorization: Bearer \$BOXD_API_TOKEN' '\$BOXD_API_URL/v1/health'" >&2
  exit 2
fi

DEVICE="${BOXD_NEXUS_DEVICE:-boxd-l1}"
API_SVC="${BOXD_API_SERVICE:-boxd-api}"
SSH_SVC="${BOXD_SSH_SERVICE:-boxd-ssh}"
VAULT_ITEM="${BOXD_VAULT_ITEM:-boxd-api-token}"
INCLUDE_SSH="${BOXD_INCLUDE_SSH:-1}"

if ! command -v nexus >/dev/null 2>&1; then
  echo "error: nexus CLI not found in PATH" >&2
  exit 127
fi

ARGS=(
  run
  --use "${DEVICE}/${API_SVC}"
)
if [[ "${INCLUDE_SSH}" == "1" ]]; then
  ARGS+=(--use "${DEVICE}/${SSH_SVC}")
fi
ARGS+=(
  --secret "BOXD_API_TOKEN=vault:${VAULT_ITEM}"
  --
  "$@"
)

exec nexus "${ARGS[@]}"
