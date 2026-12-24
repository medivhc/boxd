//! Pure-Rust `sccache` namespace isolation, anti-poisoning prefix policy,
//! scoped credential generation, and AWS SigV4 signing/verification (#9).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PROTECTED_PREFIXES: &[&str] = &["medivhc-nexus-next/", "protected/", "warmup/"];
static CRED_COUNTER: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Pure-Rust SHA-256, HMAC-SHA256, Hex & Timing-Safe Comparison
// ---------------------------------------------------------------------------

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const H256_INIT: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.chunks_exact(4).enumerate() {
        w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K256[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut state = H256_INIT;
    let mut chunks = data.chunks_exact(64);
    for block in &mut chunks {
        let arr: &[u8; 64] = block.try_into().expect("64-byte block");
        sha256_compress(&mut state, arr);
    }
    let rem = chunks.remainder();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut buf = [0u8; 128];
    buf[..rem.len()].copy_from_slice(rem);
    buf[rem.len()] = 0x80;
    let pad_blocks = if rem.len() + 1 + 8 <= 64 { 1 } else { 2 };
    let len_offset = pad_blocks * 64 - 8;
    buf[len_offset..len_offset + 8].copy_from_slice(&bit_len.to_be_bytes());

    let b0: &[u8; 64] = buf[..64].try_into().expect("64-byte block");
    sha256_compress(&mut state, b0);
    if pad_blocks == 2 {
        let b1: &[u8; 64] = buf[64..128].try_into().expect("64-byte block");
        sha256_compress(&mut state, b1);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub fn hex_decode(s: &str) -> Result<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        bail!("odd hex length");
    }
    let val = |c: u8| -> Result<u8> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => bail!("invalid hex byte"),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        out.push((val(pair[0])? << 4) | val(pair[1])?);
    }
    Ok(out)
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&sha256_bytes(data))
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha256_bytes(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(data);
    let inner_hash = sha256_bytes(&inner);

    let mut outer = [0u8; 96];
    outer[..64].copy_from_slice(&opad);
    outer[64..96].copy_from_slice(&inner_hash);
    sha256_bytes(&outer)
}

/// Constant-time slice equality to prevent timing side-channels on HMAC signatures.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Namespace Policy, Slug Sanitization & Scoped Credentials
// ---------------------------------------------------------------------------

fn is_valid_slug_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

pub fn sanitize_project_slug(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 128 {
        bail!("project_id must be 1..=128 characters");
    }
    if s.contains('/') || s.contains('\\') || s.contains("..") || s.starts_with('.') {
        bail!("invalid project_id '{s}': forbidden path characters");
    }
    if !s.bytes().all(is_valid_slug_char) {
        bail!("invalid project_id '{s}': allowed characters are [A-Za-z0-9._-]");
    }
    Ok(s.to_string())
}

pub fn sanitize_branch_slug(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 128 {
        bail!("branch must be 1..=128 characters");
    }
    if s.starts_with('/') || s.ends_with('/') || s.contains('\\') || s.contains("..") {
        bail!("invalid branch '{s}': forbidden path traversal or leading/trailing slash");
    }
    let mut segments = Vec::new();
    for seg in s.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('.') {
            bail!("invalid branch '{s}': empty or dot segment");
        }
        if !seg.bytes().all(is_valid_slug_char) {
            bail!("invalid branch '{s}': allowed characters are [A-Za-z0-9._-/]");
        }
        segments.push(seg);
    }
    let joined = segments.join("-");
    if joined.is_empty() {
        bail!("branch slug must not be empty");
    }
    Ok(joined)
}

/// Returns canonical writable prefix `projects/<project_id>/branches/<branch_slug>/`.
pub fn canonical_branch_prefix(project_id: &str, branch: &str) -> Result<String> {
    let proj = sanitize_project_slug(project_id)?;
    let br = sanitize_branch_slug(branch)?;
    Ok(format!("projects/{proj}/branches/{br}/"))
}

/// Parses comma-separated `BOXD_SCCACHE_PROTECTED_PREFIXES` into normalized prefixes.
pub fn parse_protected_prefixes_env(raw: Option<&str>) -> Vec<String> {
    let Some(s) = raw else {
        return DEFAULT_PROTECTED_PREFIXES
            .iter()
            .map(|p| (*p).to_string())
            .collect();
    };
    let list: Vec<String> = s
        .split(',')
        .map(|part| part.trim().trim_start_matches('/'))
        .filter(|part| !part.is_empty())
        .map(|part| {
            if part.ends_with('/') {
                part.to_string()
            } else {
                format!("{part}/")
            }
        })
        .collect();
    if list.is_empty() {
        DEFAULT_PROTECTED_PREFIXES
            .iter()
            .map(|p| (*p).to_string())
            .collect()
    } else {
        list
    }
}

/// Returns `true` if `key` falls inside a protected read-only prefix:
/// - `medivhc-nexus-next/`, `protected/`, `warmup/`, or any configured `protected_prefixes`
/// - any `main/` or `master/` directory segment (e.g. `*/main/`, `*/master/`, `projects/<p>/branches/main/...`)
pub fn is_protected_prefix(key: &str, protected_prefixes: &[String]) -> bool {
    let k = key.trim_start_matches('/');
    if k.is_empty() {
        return false;
    }
    let prefixes: &[String] = if protected_prefixes.is_empty() {
        &[]
    } else {
        protected_prefixes
    };
    for p in DEFAULT_PROTECTED_PREFIXES {
        let bare = p.trim_end_matches('/');
        if k.starts_with(p) || k == bare {
            return true;
        }
    }
    for p in prefixes {
        let norm = p.trim_start_matches('/');
        let bare = norm.trim_end_matches('/');
        if !norm.is_empty() && (k.starts_with(norm) || k == bare) {
            return true;
        }
    }
    let has_trailing_slash = k.ends_with('/');
    let segments: Vec<&str> = k.split('/').filter(|s| !s.is_empty()).collect();
    let dir_count = if has_trailing_slash {
        segments.len()
    } else {
        segments.len().saturating_sub(1)
    };
    for seg in segments.iter().take(dir_count) {
        if *seg == "main" || *seg == "master" {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheWriteRejection {
    ReadOnlyNamespace,
    InvalidObjectKey,
    PrefixMismatch,
    ProtectedPrefix,
}

impl CacheWriteRejection {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnlyNamespace => "read_only_namespace",
            Self::InvalidObjectKey => "invalid_object_key",
            Self::PrefixMismatch => "prefix_mismatch",
            Self::ProtectedPrefix => "protected_prefix",
        }
    }
}

/// Validates whether a namespace grant with `(prefix, writable, allow_protected_write)`
/// may `PUT` `object_key`.
pub fn validate_namespace_write(
    grant_prefix: &str,
    writable: bool,
    allow_protected_write: bool,
    object_key: &str,
    protected_prefixes: &[String],
) -> std::result::Result<(), CacheWriteRejection> {
    if !writable {
        return Err(CacheWriteRejection::ReadOnlyNamespace);
    }
    if object_key.is_empty()
        || object_key.starts_with('/')
        || object_key.contains('\\')
        || object_key.contains("..")
        || object_key.contains('\0')
    {
        return Err(CacheWriteRejection::InvalidObjectKey);
    }
    let norm_prefix = if grant_prefix.ends_with('/') {
        grant_prefix.to_string()
    } else {
        format!("{grant_prefix}/")
    };
    if !object_key.starts_with(&norm_prefix) {
        return Err(CacheWriteRejection::PrefixMismatch);
    }
    if !allow_protected_write && is_protected_prefix(object_key, protected_prefixes) {
        return Err(CacheWriteRejection::ProtectedPrefix);
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheCredentials {
    pub access_key: String,
    pub secret_key: String,
}

pub fn generate_cache_credentials() -> CacheCredentials {
    let mut entropy = [0u8; 48];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut entropy);
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = CRED_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();

    let mut ak_seed = Vec::with_capacity(80);
    ak_seed.extend_from_slice(&entropy[..24]);
    ak_seed.extend_from_slice(&nanos.to_le_bytes());
    ak_seed.extend_from_slice(&seq.to_le_bytes());
    ak_seed.extend_from_slice(&pid.to_le_bytes());
    ak_seed.extend_from_slice(b"ak");

    let mut sk_seed = Vec::with_capacity(80);
    sk_seed.extend_from_slice(&entropy[24..48]);
    sk_seed.extend_from_slice(&nanos.to_le_bytes());
    sk_seed.extend_from_slice(&seq.to_le_bytes());
    sk_seed.extend_from_slice(&pid.to_le_bytes());
    sk_seed.extend_from_slice(b"sk");

    let ak_hex = sha256_hex(&ak_seed);
    let sk_hex = sha256_hex(&sk_seed);
    CacheCredentials {
        access_key: format!("bxc_{}", &ak_hex[..20]),
        secret_key: sk_hex[..40].to_string(),
    }
}

// ---------------------------------------------------------------------------
// AWS SigV4 Canonical Request, Signing & Verification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigV4AuthHeader {
    pub access_key: String,
    pub date: String,
    pub region: String,
    pub service: String,
    pub signed_headers: Vec<String>,
    pub signature_hex: String,
}

pub fn parse_sigv4_authorization(header: &str) -> Result<SigV4AuthHeader> {
    let trimmed = header.trim();
    let rest = trimmed
        .strip_prefix("AWS4-HMAC-SHA256")
        .map(str::trim)
        .ok_or_else(|| anyhow::anyhow!("unsupported authorization scheme (expected AWS4-HMAC-SHA256)"))?;

    let mut credential: Option<String> = None;
    let mut signed_headers: Option<Vec<String>> = None;
    let mut signature: Option<String> = None;

    for part in rest.split(',') {
        let p = part.trim();
        if let Some(v) = p.strip_prefix("Credential=") {
            credential = Some(v.trim().to_string());
        } else if let Some(v) = p.strip_prefix("SignedHeaders=") {
            let list: Vec<String> = v
                .trim()
                .split(';')
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .collect();
            signed_headers = Some(list);
        } else if let Some(v) = p.strip_prefix("Signature=") {
            signature = Some(v.trim().to_ascii_lowercase());
        }
    }

    let cred = credential.ok_or_else(|| anyhow::anyhow!("missing SigV4 Credential"))?;
    let mut segs = cred.split('/');
    let access_key = segs
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid SigV4 Credential access key"))?
        .to_string();
    let date = segs
        .next()
        .filter(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| anyhow::anyhow!("invalid SigV4 Credential date"))?
        .to_string();
    let region = segs
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid SigV4 Credential region"))?
        .to_string();
    let service = segs
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid SigV4 Credential service"))?
        .to_string();
    let term = segs.next().unwrap_or("");
    if term != "aws4_request" || segs.next().is_some() {
        bail!("invalid SigV4 Credential scope terminator");
    }

    let sh = signed_headers.filter(|v| !v.is_empty()).ok_or_else(|| anyhow::anyhow!("missing SignedHeaders"))?;
    let sig = signature
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow::anyhow!("invalid SigV4 Signature"))?;

    Ok(SigV4AuthHeader {
        access_key,
        date,
        region,
        service,
        signed_headers: sh,
        signature_hex: sig,
    })
}

pub fn uri_encode(input: &str, encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && b == b'/');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn uri_encode_bytes(bytes: &[u8], encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && b == b'/');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

pub fn canonical_uri(raw_path: &str) -> String {
    if raw_path.is_empty() {
        return "/".to_string();
    }
    let decoded = percent_decode_bytes(raw_path);
    let encoded = uri_encode_bytes(&decoded, false);
    if encoded.starts_with('/') {
        encoded
    } else {
        format!("/{encoded}")
    }
}

pub fn canonical_query_string(raw_query: &str) -> String {
    if raw_query.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = raw_query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            let ek = uri_encode_bytes(&percent_decode_bytes(k), true);
            let ev = uri_encode_bytes(&percent_decode_bytes(v), true);
            (ek, ev)
        })
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn normalize_header_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_space = false;
    for ch in raw.trim().chars() {
        if ch == ' ' || ch == '\t' {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    out
}

pub fn build_canonical_request(
    method: &str,
    raw_path: &str,
    raw_query: &str,
    headers: &[(String, String)],
    signed_headers: &[String],
    payload_hash: &str,
) -> Result<(String, String)> {
    let mut header_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in headers {
        let lk = k.trim().to_ascii_lowercase();
        header_map.entry(lk).or_default().push(normalize_header_value(v));
    }

    let mut sorted_signed: Vec<String> = signed_headers
        .iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    sorted_signed.sort();
    sorted_signed.dedup();

    let mut canonical_headers = String::new();
    for h in &sorted_signed {
        let vals = header_map
            .get(h)
            .ok_or_else(|| anyhow::anyhow!("signed header '{h}' missing from request"))?;
        canonical_headers.push_str(h);
        canonical_headers.push(':');
        canonical_headers.push_str(&vals.join(","));
        canonical_headers.push('\n');
    }
    let signed_headers_str = sorted_signed.join(";");
    let c_uri = canonical_uri(raw_path);
    let c_query = canonical_query_string(raw_query);

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method.trim().to_ascii_uppercase(),
        c_uri,
        c_query,
        canonical_headers,
        signed_headers_str,
        payload_hash
    );
    Ok((canonical_request, signed_headers_str))
}

pub fn derive_sigv4_signing_key(secret_key: &str, date: &str, region: &str, service: &str) -> [u8; 32] {
    let mut k_secret = Vec::with_capacity(4 + secret_key.len());
    k_secret.extend_from_slice(b"AWS4");
    k_secret.extend_from_slice(secret_key.as_bytes());
    let k_date = hmac_sha256(&k_secret, date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// Computes AWS SigV4 headers (`x-amz-date`, `x-amz-content-sha256`, `authorization`)
/// for outbound S3 requests (e.g. `boxd-sccache-proxy` -> `rustfs`).
#[allow(clippy::too_many_arguments)]
pub fn sign_sigv4_headers(
    method: &str,
    raw_path: &str,
    raw_query: &str,
    host: &str,
    extra_headers: &[(String, String)],
    payload: &[u8],
    unsigned_payload: bool,
    access_key: &str,
    secret_key: &str,
    region: &str,
    service: &str,
    amz_date: &str,
) -> Result<Vec<(String, String)>> {
    if amz_date.len() < 8 {
        bail!("invalid amz_date '{amz_date}'");
    }
    let date = &amz_date[..8];
    let payload_hash = if unsigned_payload {
        "UNSIGNED-PAYLOAD".to_string()
    } else {
        sha256_hex(payload)
    };

    let mut all_headers = Vec::with_capacity(extra_headers.len() + 3);
    all_headers.push(("host".to_string(), host.to_string()));
    all_headers.push(("x-amz-content-sha256".to_string(), payload_hash.clone()));
    all_headers.push(("x-amz-date".to_string(), amz_date.to_string()));
    for (k, v) in extra_headers {
        let lk = k.trim().to_ascii_lowercase();
        if lk != "host" && lk != "x-amz-content-sha256" && lk != "x-amz-date" && lk != "authorization" {
            all_headers.push((lk, v.clone()));
        }
    }

    let signed_header_names: Vec<String> = all_headers.iter().map(|(k, _)| k.clone()).collect();
    let (canonical_req, signed_headers_str) = build_canonical_request(
        method,
        raw_path,
        raw_query,
        &all_headers,
        &signed_header_names,
        &payload_hash,
    )?;

    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_req.as_bytes())
    );
    let signing_key = derive_sigv4_signing_key(secret_key, date, region, service);
    let signature = hex_encode(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));

    let auth_value = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers_str}, Signature={signature}"
    );

    Ok(vec![
        ("x-amz-date".to_string(), amz_date.to_string()),
        ("x-amz-content-sha256".to_string(), payload_hash),
        ("authorization".to_string(), auth_value),
    ])
}

/// Verifies an incoming AWS SigV4 request against `expected_secret_key`.
/// Supports `x-amz-content-sha256: UNSIGNED-PAYLOAD` as well as SHA-256 hex digest verification.
pub fn verify_sigv4_request(
    method: &str,
    raw_path: &str,
    raw_query: &str,
    headers: &[(String, String)],
    payload: Option<&[u8]>,
    expected_secret_key: &str,
) -> Result<SigV4AuthHeader> {
    let auth_raw = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing Authorization header"))?;

    let parsed = parse_sigv4_authorization(auth_raw)?;

    let amz_date = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-amz-date"))
        .map(|(_, v)| v.trim().to_string())
        .ok_or_else(|| anyhow::anyhow!("missing x-amz-date header"))?;

    if !amz_date.starts_with(&parsed.date) {
        bail!("x-amz-date '{}' does not match credential date '{}'", amz_date, parsed.date);
    }

    let content_sha_hdr = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-amz-content-sha256"))
        .map(|(_, v)| v.trim().to_string());

    let payload_hash = match content_sha_hdr.as_deref() {
        Some("UNSIGNED-PAYLOAD") => "UNSIGNED-PAYLOAD".to_string(),
        Some(hex_digest) => {
            if hex_digest.len() != 64 || !hex_digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!("invalid x-amz-content-sha256 header");
            }
            let lower = hex_digest.to_ascii_lowercase();
            if let Some(body) = payload {
                let actual = sha256_hex(body);
                if !constant_time_eq(actual.as_bytes(), lower.as_bytes()) {
                    bail!("x-amz-content-sha256 payload digest mismatch");
                }
            }
            lower
        }
        None => match payload {
            Some(body) => sha256_hex(body),
            None => sha256_hex(b""),
        },
    };

    let (canonical_req, _) = build_canonical_request(
        method,
        raw_path,
        raw_query,
        headers,
        &parsed.signed_headers,
        &payload_hash,
    )?;

    let scope = format!(
        "{}/{}/{}/aws4_request",
        parsed.date, parsed.region, parsed.service
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_req.as_bytes())
    );
    let signing_key = derive_sigv4_signing_key(
        expected_secret_key,
        &parsed.date,
        &parsed.region,
        &parsed.service,
    );
    let expected_sig = hex_encode(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));

    if !constant_time_eq(expected_sig.as_bytes(), parsed.signature_hex.as_bytes()) {
        bail!("SigV4 signature mismatch");
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_and_hmac_match_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // RFC 4231 Test Case 1
        let key = [0x0bu8; 20];
        let data = b"Hi There";
        assert_eq!(
            hex_encode(&hmac_sha256(&key, data)),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn branch_sanitization_and_protected_prefix_policy() {
        assert_eq!(
            canonical_branch_prefix("demo-app", "feat/android-v1").unwrap(),
            "projects/demo-app/branches/feat-android-v1/"
        );
        assert!(canonical_branch_prefix("demo-app", "../evil").is_err());
        assert!(canonical_branch_prefix("../bad", "feat").is_err());
        assert!(canonical_branch_prefix("demo", "/leading").is_err());

        let protected = parse_protected_prefixes_env(None);
        assert!(is_protected_prefix("medivhc-nexus-next/abc", &protected));
        assert!(is_protected_prefix("protected/foo", &protected));
        assert!(is_protected_prefix("warmup/bar", &protected));
        assert!(is_protected_prefix("projects/demo/branches/main/.sccache_check", &protected));
        assert!(is_protected_prefix("projects/demo/branches/master/obj", &protected));
        assert!(is_protected_prefix("projects/demo/branches/main/", &protected));
        assert!(!is_protected_prefix("projects/demo/branches/feat-android/obj", &protected));

        let grant = "projects/demo/branches/feat-android/";
        assert!(
            validate_namespace_write(grant, true, false, "projects/demo/branches/feat-android/a/b", &protected)
                .is_ok()
        );
        assert_eq!(
            validate_namespace_write(grant, false, false, "projects/demo/branches/feat-android/a", &protected),
            Err(CacheWriteRejection::ReadOnlyNamespace)
        );
        assert_eq!(
            validate_namespace_write(grant, true, false, "projects/demo/branches/other/a", &protected),
            Err(CacheWriteRejection::PrefixMismatch)
        );
        assert_eq!(
            validate_namespace_write("medivhc-nexus-next/", true, false, "medivhc-nexus-next/x", &protected),
            Err(CacheWriteRejection::ProtectedPrefix)
        );
        assert!(
            validate_namespace_write("medivhc-nexus-next/", true, true, "medivhc-nexus-next/x", &protected)
                .is_ok()
        );
    }

    #[test]
    fn generates_unique_credentials() {
        let c1 = generate_cache_credentials();
        let c2 = generate_cache_credentials();
        assert!(c1.access_key.starts_with("bxc_"));
        assert_eq!(c1.secret_key.len(), 40);
        assert_ne!(c1.access_key, c2.access_key);
        assert_ne!(c1.secret_key, c2.secret_key);
    }

    #[test]
    fn sigv4_sign_and_verify_roundtrip_and_official_vector() {
        // Official AWS SigV4 GetObject vector (docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html)
        let ak = "AKIAIOSFODNN7EXAMPLE";
        let sk = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let amz_date = "20130524T000000Z";
        let host = "examplebucket.s3.amazonaws.com";
        let signed = sign_sigv4_headers(
            "GET",
            "/test.txt",
            "",
            host,
            &[("range".to_string(), "bytes=0-9".to_string())],
            b"",
            false,
            ak,
            sk,
            "us-east-1",
            "s3",
            amz_date,
        )
        .unwrap();
        let auth = signed
            .iter()
            .find(|(k, _)| k == "authorization")
            .unwrap()
            .1
            .clone();
        assert!(
            auth.contains("Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"),
            "unexpected signature: {auth}"
        );

        // Verify roundtrip including UNSIGNED-PAYLOAD and query sorting
        let creds = generate_cache_credentials();
        let hdrs = sign_sigv4_headers(
            "PUT",
            "/boxd-sccache/projects/demo/branches/feat/obj1",
            "list-type=2&prefix=projects%2Fdemo%2F",
            "172.16.0.1:9002",
            &[],
            b"hello-cache",
            true,
            &creds.access_key,
            &creds.secret_key,
            "us-east-1",
            "s3",
            "20261224T073000Z",
        )
        .unwrap();
        let mut req_headers = vec![("host".to_string(), "172.16.0.1:9002".to_string())];
        req_headers.extend(hdrs);

        let verified = verify_sigv4_request(
            "PUT",
            "/boxd-sccache/projects/demo/branches/feat/obj1",
            "prefix=projects%2Fdemo%2F&list-type=2",
            &req_headers,
            Some(b"hello-cache"),
            &creds.secret_key,
        )
        .unwrap();
        assert_eq!(verified.access_key, creds.access_key);

        // Wrong secret must fail
        assert!(
            verify_sigv4_request(
                "PUT",
                "/boxd-sccache/projects/demo/branches/feat/obj1",
                "prefix=projects%2Fdemo%2F&list-type=2",
                &req_headers,
                Some(b"hello-cache"),
                "wrong-secret",
            )
            .is_err()
        );
    }

    #[test]
    fn canonical_uri_and_sigv4_preserve_plus_as_percent_2b() {
        assert_eq!(
            canonical_uri("/b/projects/p/branches/feat-1/foo+bar"),
            "/b/projects/p/branches/feat-1/foo%2Bbar"
        );
        assert_eq!(
            canonical_uri("/b/projects/p/branches/feat-1/foo%2Bbar"),
            "/b/projects/p/branches/feat-1/foo%2Bbar"
        );
        assert_eq!(
            canonical_query_string("prefix=foo+bar&list-type=2"),
            "list-type=2&prefix=foo%2Bbar"
        );

        let creds = generate_cache_credentials();
        let path_with_plus = "/b/projects/p/branches/feat-1/foo+bar";
        let path_encoded_plus = "/b/projects/p/branches/feat-1/foo%2Bbar";
        let query_with_plus = "prefix=foo+bar&list-type=2";
        let query_encoded_plus = "list-type=2&prefix=foo%2Bbar";

        let hdrs = sign_sigv4_headers(
            "PUT",
            path_with_plus,
            query_with_plus,
            "172.16.0.1:9002",
            &[],
            b"plus-payload",
            false,
            &creds.access_key,
            &creds.secret_key,
            "us-east-1",
            "s3",
            "20261224T085000Z",
        )
        .unwrap();
        let mut req_headers = vec![("host".to_string(), "172.16.0.1:9002".to_string())];
        req_headers.extend(hdrs);

        let verified_raw = verify_sigv4_request(
            "PUT",
            path_with_plus,
            query_with_plus,
            &req_headers,
            Some(b"plus-payload"),
            &creds.secret_key,
        )
        .unwrap();
        assert_eq!(verified_raw.access_key, creds.access_key);

        let verified_encoded = verify_sigv4_request(
            "PUT",
            path_encoded_plus,
            query_encoded_plus,
            &req_headers,
            Some(b"plus-payload"),
            &creds.secret_key,
        )
        .unwrap();
        assert_eq!(verified_encoded.access_key, creds.access_key);
    }
}
