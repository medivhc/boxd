#!/usr/bin/env bash
# Self-healing Nexus tunnel guardian for `boxd-l1/boxd-api` (+ optional `boxd-ssh`).
#
# Replaces brittle `nohup nexus connect ... &` invocations:
#   - Exponential backoff reconnect on dial timeout or ~80s idle relay drops.
#   - Periodic `/v1/health` watchdog restarts stalled tunnels automatically.
#   - Cleans up ONLY its own child PIDs on SIGINT/SIGTERM (never `pkill -f nexus`).
#
# Usage:
#   ./scripts/boxd-connect.sh
#   ./scripts/boxd-connect.sh --api-port 17420 --ssh-port 12222
#   ./scripts/boxd-connect.sh --no-ssh
#
# Optional env overrides:
#   BOXD_NEXUS_DEVICE=boxd-l1  BOXD_API_SERVICE=boxd-api  BOXD_SSH_SERVICE=boxd-ssh
set -euo pipefail

DEVICE="${BOXD_NEXUS_DEVICE:-boxd-l1}"
API_SVC="${BOXD_API_SERVICE:-boxd-api}"
SSH_SVC="${BOXD_SSH_SERVICE:-boxd-ssh}"
API_LISTEN="127.0.0.1:7420"
SSH_LISTEN="127.0.0.1:2222"
WITH_SSH=1
HEALTH_INTERVAL=25

while [[ $# -gt 0 ]]; do
  case "$1" in
    --api-port) API_LISTEN="127.0.0.1:$2"; shift 2 ;;
    --ssh-port) SSH_LISTEN="127.0.0.1:$2"; shift 2 ;;
    --no-ssh) WITH_SSH=0; shift ;;
    --interval) HEALTH_INTERVAL="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,15p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

command -v nexus >/dev/null 2>&1 || { echo "error: nexus CLI not found in PATH" >&2; exit 127; }

API_PID=""
SSH_PID=""

stop_children() {
  if [[ -n "${API_PID}" ]] && kill -0 "${API_PID}" 2>/dev/null; then
    kill "${API_PID}" 2>/dev/null || true
    wait "${API_PID}" 2>/dev/null || true
  fi
  if [[ -n "${SSH_PID}" ]] && kill -0 "${SSH_PID}" 2>/dev/null; then
    kill "${SSH_PID}" 2>/dev/null || true
    wait "${SSH_PID}" 2>/dev/null || true
  fi
  API_PID=""
  SSH_PID=""
}
trap stop_children EXIT INT TERM

start_tunnel() {
  local svc="$1" listen="$2"
  nexus connect "${DEVICE}/${svc}" --listen "${listen}" >/tmp/boxd-connect-"${svc}".log 2>&1 &
  echo $!
}

check_health() {
  curl -fsS --max-time 5 "http://${API_LISTEN}/v1/health" >/dev/null 2>&1
}

backoff=1
echo "[boxd-connect] supervising ${DEVICE}/${API_SVC} -> ${API_LISTEN} (ssh=${WITH_SSH}: ${SSH_LISTEN})"
while true; do
  if [[ -z "${API_PID}" ]] || ! kill -0 "${API_PID}" 2>/dev/null; then
    API_PID="$(start_tunnel "${API_SVC}" "${API_LISTEN}")"
    echo "[boxd-connect] started ${API_SVC} pid=${API_PID}"
    sleep 1
  fi
  if [[ "${WITH_SSH}" == "1" ]] && { [[ -z "${SSH_PID}" ]] || ! kill -0 "${SSH_PID}" 2>/dev/null; }; then
    SSH_PID="$(start_tunnel "${SSH_SVC}" "${SSH_LISTEN}")"
    echo "[boxd-connect] started ${SSH_SVC} pid=${SSH_PID}"
  fi

  if check_health; then
    if [[ "${backoff}" -gt 1 ]]; then
      echo "[boxd-connect] tunnel healthy again at http://${API_LISTEN}"
    fi
    backoff=1
    sleep "${HEALTH_INTERVAL}"
  else
    echo "[boxd-connect] health check failed on ${API_LISTEN}; restarting api tunnel in ${backoff}s" >&2
    if [[ -n "${API_PID}" ]] && kill -0 "${API_PID}" 2>/dev/null; then
      kill "${API_PID}" 2>/dev/null || true
      wait "${API_PID}" 2>/dev/null || true
    fi
    API_PID=""
    sleep "${backoff}"
    backoff=$(( backoff * 2 ))
    [[ "${backoff}" -gt 30 ]] && backoff=30
  fi
done
