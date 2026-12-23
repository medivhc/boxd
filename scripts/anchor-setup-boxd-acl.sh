#!/usr/bin/env bash
# Anchor (Nexus management device) setup script & checklist for boxd-l1 (a7c0c745).
#
# Because Nexus restricts `vault put`, `vault policy`, and `agent issue` to the
# management device (`anchor`, 4259f76b), this script MUST be run on `anchor`
# (or printed with --dry-run anywhere to inspect exact commands).
#
# What it sets up:
#   1. Stores `BOXD_API_TOKEN` in Nexus Vault as `boxd-api-token` (synced only to
#      explicitly authorized devices, never written to tracked files).
#   2. Optionally enables `--signed on` release policy on `boxd-api-token` so
#      agents must get biometric phone approval before reading the token.
#   3. Issues a least-privilege `nxa1-` agent credential (`boxd-dev`) scoped only
#      to `boxd-l1/svc/boxd-api`, `boxd-l1/svc/boxd-ssh`, and read-only `boxd-docs`
#      (NO `term.exec@boxd-l1`, NO `drive.write`, NO access to other devices).
#
# Note on ACL directionality:
#   In Nexus v0.6.11, member nodes (`boxd-l1`) are NOT management devices, so they
#   cannot call `agent issue` / `device revoke` / `vault policy`. For agents that
#   should only use boxd (and never touch other LAN/VPN devices), always give them
#   the scoped `nxa1-` credential issued below instead of joining them as full
#   member devices. If you previously enrolled a temporary sandbox member device,
#   you can revoke it on `anchor` with: `nexus device revoke <device-name>`.
#
# Usage:
#   ./scripts/anchor-setup-boxd-acl.sh --dry-run
#   ./scripts/anchor-setup-boxd-acl.sh \
#     --device sandbox-dev \
#     --agent-label boxd-dev \
#     --ttl 7d \
#     --token-stdin <<< "$BOXD_API_TOKEN"
#   ./scripts/anchor-setup-boxd-acl.sh --token-from-ssh boxd@192.168.133.10 --signed
set -euo pipefail

DRY_RUN=0
ENABLE_SIGNED=0
MAX_TTL=""
AGENT_LABEL="boxd-dev"
AGENT_TTL="7d"
AGENT_OUT="${HOME}/.config/nexus/boxd-dev.cred"
VAULT_ITEM="boxd-api-token"
BOXD_DEVICE="boxd-l1"
DOCS_WS="boxd-docs"
EXTRA_DEVICES=()
TOKEN_FROM_SSH=""
TOKEN_STDIN=0
INCLUDE_DOCS_WRITE=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) DRY_RUN=1; shift ;;
    --signed) ENABLE_SIGNED=1; shift ;;
    --max-ttl) MAX_TTL="$2"; shift 2 ;;
    --device) EXTRA_DEVICES+=("$2"); shift 2 ;;
    --agent-label) AGENT_LABEL="$2"; shift 2 ;;
    --ttl) AGENT_TTL="$2"; shift 2 ;;
    --out) AGENT_OUT="$2"; shift 2 ;;
    --vault-item) VAULT_ITEM="$2"; shift 2 ;;
    --boxd-device) BOXD_DEVICE="$2"; shift 2 ;;
    --docs-ws) DOCS_WS="$2"; shift 2 ;;
    --docs-write) INCLUDE_DOCS_WRITE=1; shift ;;
    --token-from-ssh) TOKEN_FROM_SSH="$2"; shift 2 ;;
    --token-stdin) TOKEN_STDIN=1; shift ;;
    -h|--help)
      sed -n '2,30p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

DEVICE_ARGS=(--device "${BOXD_DEVICE}")
for d in "${EXTRA_DEVICES[@]}"; do
  DEVICE_ARGS+=(--device "$d")
done

VAULT_PUT_CMD=(nexus vault put "${VAULT_ITEM}" "${DEVICE_ARGS[@]}")
if [[ "${ENABLE_SIGNED}" == "1" ]]; then
  VAULT_PUT_CMD+=(--signed)
  if [[ -n "${MAX_TTL}" ]]; then
    VAULT_PUT_CMD+=(--max-ttl "${MAX_TTL}")
  fi
fi

GRANT_ARGS=(
  --grant "svc.connect@${BOXD_DEVICE}/svc/boxd-api"
  --grant "svc.connect@${BOXD_DEVICE}/svc/boxd-ssh"
  --grant "drive.read@*/drive/${DOCS_WS}"
)
if [[ "${INCLUDE_DOCS_WRITE}" == "1" ]]; then
  GRANT_ARGS+=(--grant "drive.write@*/drive/${DOCS_WS}")
fi

AGENT_ISSUE_CMD=(
  nexus agent issue
  --label "${AGENT_LABEL}"
  "${GRANT_ARGS[@]}"
  --ttl "${AGENT_TTL}"
  --out "${AGENT_OUT}"
)

if [[ "${DRY_RUN}" == "1" ]]; then
  cat <<EOF
# === Dry-run plan for anchor (Nexus management device) ===
# 1. Verify this host is the management device:
nexus status

# 2. Store BOXD_API_TOKEN in Nexus Vault (reads value from stdin; never printed):
#    Option A (pull over SSH from boxd-l1):
#      ssh boxd@192.168.133.10 "sudo awk -F= '/^BOXD_API_TOKEN=/{sub(/^[^=]*=/,\"\"); print}' /etc/boxd/boxd.env" | ${VAULT_PUT_CMD[*]}
#    Option B (pipe from local env / file):
#      printf '%s' "\$BOXD_API_TOKEN" | ${VAULT_PUT_CMD[*]}
EOF
  if [[ "${ENABLE_SIGNED}" == "1" ]]; then
    POLICY_EXTRA=""
    [[ -n "${MAX_TTL}" ]] && POLICY_EXTRA=" --max-ttl ${MAX_TTL}"
    echo "#    (Optional explicit policy update): nexus vault policy ${VAULT_ITEM} --signed on${POLICY_EXTRA}"
  fi
  cat <<EOF

# 3. Issue least-privilege agent credential (writes mode 0600 file):
mkdir -p "$(dirname "${AGENT_OUT}")"
${AGENT_ISSUE_CMD[*]}

# 4. Recommended ACL audit on anchor:
nexus vault ls
nexus agent ls
# To revoke any overly broad temporary member device (replace <name>):
#   nexus device revoke <name>
# Note: on boxd-l1, keep BOXD_SSH_MODE=gateway and configure pubkey allowlist at
#   /etc/boxd/ssh_authorized_keys (or BOXD_SSH_AUTHORIZED_KEYS) so only authorized
#   users/agents can open SSH sessions to L2 VMs.
EOF
  exit 0
fi

# Safety check: refuse to overwrite unless user explicitly handles vault rotation.
if [[ "${TOKEN_STDIN}" == "1" && -n "${TOKEN_FROM_SSH}" ]]; then
  echo "error: specify at most one of --token-stdin or --token-from-ssh" >&2
  exit 2
fi

if [[ "${TOKEN_STDIN}" == "1" ]]; then
  IFS= read -r TOKEN_VAL || true
  if [[ -z "${TOKEN_VAL}" ]]; then
    echo "error: empty token on stdin" >&2
    exit 1
  fi
  printf '%s' "${TOKEN_VAL}" | "${VAULT_PUT_CMD[@]}"
  unset TOKEN_VAL
elif [[ -n "${TOKEN_FROM_SSH}" ]]; then
  TOKEN_VAL="$(ssh -o ConnectTimeout=8 "${TOKEN_FROM_SSH}" "sudo awk -F= '/^BOXD_API_TOKEN=/{sub(/^[^=]*=/,\"\"); print}' /etc/boxd/boxd.env")"
  if [[ -z "${TOKEN_VAL}" ]]; then
    echo "error: failed to read BOXD_API_TOKEN from ${TOKEN_FROM_SSH}:/etc/boxd/boxd.env" >&2
    exit 1
  fi
  printf '%s' "${TOKEN_VAL}" | "${VAULT_PUT_CMD[@]}"
  unset TOKEN_VAL
else
  echo "Skipping vault put (pass --token-stdin or --token-from-ssh to store ${VAULT_ITEM})."
fi

mkdir -p "$(dirname "${AGENT_OUT}")"
chmod 700 "$(dirname "${AGENT_OUT}")"
"${AGENT_ISSUE_CMD[@]}"
chmod 600 "${AGENT_OUT}"

echo "Done."
echo "  Vault item: ${VAULT_ITEM}"
echo "  Agent cred: ${AGENT_OUT} (mode 0600, label=${AGENT_LABEL}, ttl=${AGENT_TTL})"
echo "  Next on client: nexus vault sync && NEXUS_AGENT=${AGENT_OUT} ./scripts/boxd-vault-run.sh -- ..."
