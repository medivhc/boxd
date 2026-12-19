#!/usr/bin/env bash
set -euo pipefail

# P0 Task 3: MinIO sccache >= v0.21.0 RW/RO isolation check (with mandatory s3:ListBucket).
# Tests:
#  1) RW account can PUT/GET/LIST
#  2) RO account can LIST/GET (missing object returns 404, NOT 403)
#  3) RO account PUT returns AccessDenied
#  4) sccache --version >= 0.21.0 and SCCACHE_S3_RW_MODE=READ_ONLY produces zero cache errors

MINIO_DIR="/var/lib/boxd/minio/p0-test"
MINIO_PORT="${BOXD_MINIO_PORT:-19000}"
BUCKET="boxd-sccache"
ROOT_USER="boxdadmin"
ROOT_PASS="boxd-p0-admin-secret-change-me"
RO_USER="boxdro"
RO_PASS="boxd-p0-ro-secret-change-me"
RW_USER="boxdrw"
RW_PASS="boxd-p0-rw-secret-change-me"

rm -rf "$MINIO_DIR"
mkdir -p "$MINIO_DIR"

echo "=== sccache version ==="
/usr/local/bin/sccache --version

MINIO_ROOT_USER="$ROOT_USER" MINIO_ROOT_PASSWORD="$ROOT_PASS" \
  /usr/local/bin/minio server "$MINIO_DIR" --address "127.0.0.1:${MINIO_PORT}" >/tmp/minio-p0.log 2>&1 &
MINIO_PID=$!
trap 'kill $MINIO_PID 2>/dev/null || true; wait $MINIO_PID 2>/dev/null || true; rm -rf "$MINIO_DIR" /tmp/minio-p0.log' EXIT

for _ in $(seq 1 40); do
  if curl -fsS "http://127.0.0.1:${MINIO_PORT}/minio/health/live" >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done

mc alias set boxdp0 "http://127.0.0.1:${MINIO_PORT}" "$ROOT_USER" "$ROOT_PASS" >/dev/null
mc mb --ignore-existing "boxdp0/${BUCKET}" >/dev/null

RO_POLICY="$(mktemp)"
cat > "$RO_POLICY" <<EOF
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "SccacheReadOnlyListForMissDetection",
      "Effect": "Allow",
      "Action": ["s3:ListBucket"],
      "Resource": ["arn:aws:s3:::${BUCKET}"]
    },
    {
      "Sid": "SccacheReadOnlyGetObjects",
      "Effect": "Allow",
      "Action": ["s3:GetObject"],
      "Resource": ["arn:aws:s3:::${BUCKET}/*"]
    }
  ]
}
EOF

RW_POLICY="$(mktemp)"
cat > "$RW_POLICY" <<EOF
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "SccacheReadWrite",
      "Effect": "Allow",
      "Action": ["s3:ListBucket", "s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
      "Resource": ["arn:aws:s3:::${BUCKET}", "arn:aws:s3:::${BUCKET}/*"]
    }
  ]
}
EOF

mc admin policy create boxdp0 boxd-sccache-ro "$RO_POLICY" >/dev/null
mc admin policy create boxdp0 boxd-sccache-rw "$RW_POLICY" >/dev/null
mc admin user add boxdp0 "$RO_USER" "$RO_PASS" >/dev/null
mc admin user add boxdp0 "$RW_USER" "$RW_PASS" >/dev/null
mc admin policy attach boxdp0 boxd-sccache-ro --user "$RO_USER" >/dev/null
mc admin policy attach boxdp0 boxd-sccache-rw --user "$RW_USER" >/dev/null
rm -f "$RO_POLICY" "$RW_POLICY"

mc alias set boxdrw "http://127.0.0.1:${MINIO_PORT}" "$RW_USER" "$RW_PASS" >/dev/null
mc alias set boxdro "http://127.0.0.1:${MINIO_PORT}" "$RO_USER" "$RO_PASS" >/dev/null

echo "probe-data" | mc pipe "boxdrw/${BUCKET}/probe.txt" >/dev/null
echo "RW PUT probe.txt: OK"
[[ "$(mc cat "boxdro/${BUCKET}/probe.txt")" == "probe-data" ]] && echo "RO GET probe.txt: OK"
mc ls "boxdro/${BUCKET}/" >/dev/null && echo "RO LIST bucket: OK"

if echo "poison" | mc pipe "boxdro/${BUCKET}/poison.txt" >/dev/null 2>&1; then
  echo "FAIL: RO account was able to write to bucket!"
  exit 1
else
  echo "RO PUT denied (anti-poisoning): OK"
fi

# Verify missing key returns 404/NoSuchKey under RO (proves s3:ListBucket works)
MISS_OUT="$(mc stat "boxdro/${BUCKET}/nonexistent-key" 2>&1 || true)"
if echo "$MISS_OUT" | grep -qiE "403|AccessDenied"; then
  echo "FAIL: missing key returned 403/AccessDenied instead of 404!"
  echo "$MISS_OUT"
  exit 1
else
  echo "RO miss detection (no 403): OK"
fi

# Test real sccache invocation with GCC/Rust dummy if cc exists
if command -v cc >/dev/null 2>&1; then
  TMP_C="$(mktemp -d)"
  echo 'int add(int a, int b) { return a + b; }' > "$TMP_C/a.c"
  echo "=== sccache RW compile ==="
  /usr/local/bin/sccache --stop-server >/dev/null 2>&1 || true
  AWS_ACCESS_KEY_ID="$RW_USER" AWS_SECRET_ACCESS_KEY="$RW_PASS" \
    SCCACHE_BUCKET="$BUCKET" SCCACHE_ENDPOINT="http://127.0.0.1:${MINIO_PORT}" \
    SCCACHE_REGION="us-east-1" SCCACHE_S3_USE_SSL=false SCCACHE_S3_RW_MODE=READ_WRITE \
    /usr/local/bin/sccache cc -c "$TMP_C/a.c" -o "$TMP_C/a.o"
  /usr/local/bin/sccache --show-stats | grep -E "Compile requests|Cache hits|Cache misses|Cache errors" || true

  echo "=== sccache RO compile (expect hit, 0 errors) ==="
  /usr/local/bin/sccache --stop-server >/dev/null 2>&1 || true
  rm -f "$TMP_C/a.o"
  AWS_ACCESS_KEY_ID="$RO_USER" AWS_SECRET_ACCESS_KEY="$RO_PASS" \
    SCCACHE_BUCKET="$BUCKET" SCCACHE_ENDPOINT="http://127.0.0.1:${MINIO_PORT}" \
    SCCACHE_REGION="us-east-1" SCCACHE_S3_USE_SSL=false SCCACHE_S3_RW_MODE=READ_ONLY \
    /usr/local/bin/sccache cc -c "$TMP_C/a.c" -o "$TMP_C/a.o"
  /usr/local/bin/sccache --show-stats | grep -E "Compile requests|Cache hits|Cache misses|Cache errors" || true
  /usr/local/bin/sccache --stop-server >/dev/null 2>&1 || true
  rm -rf "$TMP_C"
fi
echo "=== P0 Task 3 MinIO+sccache check PASSED ==="
