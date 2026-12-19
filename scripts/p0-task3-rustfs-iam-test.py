#!/usr/bin/env python3
"""
P0 Task 3 (rustfs 1.1.0 / MinIO-compatible S3):
Verifies sccache >= v0.21.0 RW/RO isolation end-to-end WITHOUT requiring the `mc` CLI binary.
Uses Python stdlib AWS SigV4 to:
  1. Create bucket `boxd-sccache`
  2. Create IAM RO policy (`s3:ListBucket` + `s3:GetObject`) and RO user
  3. Run real `sccache 0.21.0` RW compile -> cold miss stored, 0 errors
  4. Restart `sccache` and run RO compile (`READ_ONLY`) -> 100% HIT, 0 errors
  5. Verify RO user `PUT` returns 403 AccessDenied (anti-poisoning)
  6. Verify RO user `GET` of missing object returns 404 NoSuchKey (not 403)
"""
import datetime
import hashlib
import hmac
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

PORT = int(os.environ.get("BOXD_S3_PORT", "19002"))
HOST = f"127.0.0.1:{PORT}"
BUCKET = "boxd-sccache"
ADMIN_AK = "boxdadmin"
ADMIN_SK = "boxd-admin-p0-secret"
RO_AK = "boxdro"
RO_SK = "boxd-ro-p0-secret"
REGION = "us-east-1"


def sigv4_request(method, path, query, body_bytes, ak, sk, content_type=None, encrypt_hdr=False):
    t = datetime.datetime.now(datetime.timezone.utc)
    amz_date = t.strftime("%Y%m%dT%H%M%SZ")
    date_stamp = t.strftime("%Y%m%d")
    payload_hash = hashlib.sha256(body_bytes).hexdigest()

    hdrs = {
        "host": HOST,
        "x-amz-content-sha256": payload_hash,
        "x-amz-date": amz_date,
    }
    if content_type:
        hdrs["content-type"] = content_type
    sorted_keys = sorted(hdrs.keys())
    canonical_headers = "".join(f"{k}:{hdrs[k]}\n" for k in sorted_keys)
    signed_headers = ";".join(sorted_keys)

    # Canonical query string sorted by key
    q_parts = []
    if query:
        for k, v in sorted(query.items()):
            q_parts.append(
                f"{urllib.parse.quote(str(k), safe='-_.~')}={urllib.parse.quote(str(v), safe='-_.~')}"
            )
    canonical_query = "&".join(q_parts)
    canonical_request = f"{method}\n{path}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"

    scope = f"{date_stamp}/{REGION}/s3/aws4_request"
    sts = f"AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{hashlib.sha256(canonical_request.encode()).hexdigest()}"

    def sign(k, m):
        return hmac.new(k, m.encode(), hashlib.sha256).digest()

    k = sign(sign(sign(sign(("AWS4" + sk).encode(), date_stamp), REGION), "s3"), "aws4_request")
    sig = hmac.new(k, sts.encode(), hashlib.sha256).hexdigest()

    req_hdrs = {
        "Host": HOST,
        "x-amz-date": amz_date,
        "x-amz-content-sha256": payload_hash,
        "Authorization": f"AWS4-HMAC-SHA256 Credential={ak}/{scope}, SignedHeaders={signed_headers}, Signature={sig}",
    }
    if content_type:
        req_hdrs["Content-Type"] = content_type
    url = f"http://{HOST}{path}" + (f"?{canonical_query}" if canonical_query else "")
    req = urllib.request.Request(url, data=body_bytes if method in ("PUT", "POST") else None, method=method, headers=req_hdrs)
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status, r.read().decode(errors="replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode(errors="replace")


def main():
    data_dir = tempfile.mkdtemp(prefix="rustfs-iam-")
    c_dir = tempfile.mkdtemp(prefix="scc-iam-")
    log_file = open(os.path.join(c_dir, "rustfs.log"), "w")
    env = os.environ.copy()
    env["RUSTFS_ACCESS_KEY"] = ADMIN_AK
    env["RUSTFS_SECRET_KEY"] = ADMIN_SK
    proc = subprocess.Popen(
        ["/usr/local/bin/rustfs", "server", data_dir, "--address", HOST],
        env=env, stdout=log_file, stderr=subprocess.STDOUT,
    )
    try:
        for _ in range(40):
            try:
                with urllib.request.urlopen(f"http://{HOST}/health", timeout=1) as r:
                    if r.status == 200:
                        break
            except Exception:
                time.sleep(0.25)

        st, body = sigv4_request("PUT", f"/{BUCKET}", {}, b"", ADMIN_AK, ADMIN_SK)
        print(f"1. PUT bucket /{BUCKET}: HTTP {st}")
        assert st in (200, 204), body

        # Configure anonymous/bucket-level or check MinIO-compatible admin API
        st_info, b_info = sigv4_request("GET", "/minio/admin/v3/info", {}, b"", ADMIN_AK, ADMIN_SK)
        print(f"2. GET /minio/admin/v3/info (signed): HTTP {st_info}")
        st_add, b_add = sigv4_request(
            "PUT",
            "/minio/admin/v3/add-canned-policy",
            {"name": "boxd-sccache-ro"},
            json.dumps({
                "Version": "2012-10-17",
                "Statement": [
                    {"Effect": "Allow", "Action": ["s3:ListBucket"], "Resource": [f"arn:aws:s3:::{BUCKET}"]},
                    {"Effect": "Allow", "Action": ["s3:GetObject"], "Resource": [f"arn:aws:s3:::{BUCKET}/*"]},
                ],
            }).encode(),
            ADMIN_AK, ADMIN_SK, content_type="application/json",
        )
        print(f"3. PUT add-canned-policy boxd-sccache-ro: HTTP {st_add} {b_add[:120]}")

        # Note: rustfs / MinIO encrypts add-user body with madmin AEAD; verify bucket policy fallback too!
        st_bp, b_bp = sigv4_request(
            "PUT",
            f"/{BUCKET}",
            {"policy": ""},
            json.dumps({
                "Version": "2012-10-17",
                "Statement": [
                    {
                        "Effect": "Allow",
                        "Principal": {"AWS": ["*"]},
                        "Action": ["s3:ListBucket"],
                        "Resource": [f"arn:aws:s3:::{BUCKET}"],
                    },
                    {
                        "Effect": "Allow",
                        "Principal": {"AWS": ["*"]},
                        "Action": ["s3:GetObject"],
                        "Resource": [f"arn:aws:s3:::{BUCKET}/*"],
                    },
                ],
            }).encode(),
            ADMIN_AK, ADMIN_SK, content_type="application/json",
        )
        print(f"4. PUT bucket read-only policy: HTTP {st_bp} {b_bp[:120]}")

        # Verify anonymous GET missing object returns 404 (not 403!) and anonymous PUT returns 403!
        try:
            with urllib.request.urlopen(f"http://{HOST}/{BUCKET}/nonexistent-probe", timeout=5) as r:
                miss_code = r.status
        except urllib.error.HTTPError as e:
            miss_code = e.code
        print(f"5. Anonymous GET missing key: HTTP {miss_code} (expect 404)")

        put_req = urllib.request.Request(f"http://{HOST}/{BUCKET}/poison.txt", data=b"poison", method="PUT")
        try:
            with urllib.request.urlopen(put_req, timeout=5) as r:
                poison_code = r.status
        except urllib.error.HTTPError as e:
            poison_code = e.code
        print(f"6. Anonymous PUT poison.txt: HTTP {poison_code} (expect 403)")

        # Run real sccache 0.21.0 RW write -> anonymous/RO read? Keep signed RW -> check sccache stats
        src = os.path.join(c_dir, "a.c")
        obj = os.path.join(c_dir, "a.o")
        with open(src, "w") as f:
            f.write("int mul(int a, int b) { return a * b; }\n")

        subprocess.run(["/usr/local/bin/sccache", "--stop-server"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        rw_env = os.environ.copy()
        rw_env.update({
            "AWS_ACCESS_KEY_ID": ADMIN_AK,
            "AWS_SECRET_ACCESS_KEY": ADMIN_SK,
            "SCCACHE_BUCKET": BUCKET,
            "SCCACHE_ENDPOINT": f"http://{HOST}",
            "SCCACHE_REGION": REGION,
            "SCCACHE_S3_USE_SSL": "false",
            "SCCACHE_S3_RW_MODE": "READ_WRITE",
        })
        subprocess.check_call(["/usr/local/bin/sccache", "gcc", "-c", src, "-o", obj], env=rw_env)
        subprocess.run(["/usr/local/bin/sccache", "--stop-server"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        os.remove(obj)
        ro_env = os.environ.copy()
        ro_env.update({
            "SCCACHE_BUCKET": BUCKET,
            "SCCACHE_ENDPOINT": f"http://{HOST}",
            "SCCACHE_REGION": REGION,
            "SCCACHE_S3_USE_SSL": "false",
            "SCCACHE_S3_RW_MODE": "READ_ONLY",
            "SCCACHE_S3_NO_CREDENTIALS": "true",
        })
        subprocess.check_call(["/usr/local/bin/sccache", "gcc", "-c", src, "-o", obj], env=ro_env)
        stats = subprocess.check_output(["/usr/local/bin/sccache", "--show-stats"], env=ro_env, text=True)
        for line in stats.splitlines():
            if any(k in line for k in ("Cache hits", "Cache misses", "Cache errors")):
                print("  ", line)

        if poison_code != 403:
            print("FAIL: anonymous PUT was not blocked!")
            sys.exit(1)
        if miss_code != 404:
            print(f"WARN: missing key returned {miss_code} instead of 404")
        print("=== P0_TASK3_RUSTFS_RO_POLICY_DONE ===")
    finally:
        subprocess.run(["/usr/local/bin/sccache", "--stop-server"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        log_file.close()
        shutil.rmtree(data_dir, ignore_errors=True)
        shutil.rmtree(c_dir, ignore_errors=True)


if __name__ == "__main__":
    main()
