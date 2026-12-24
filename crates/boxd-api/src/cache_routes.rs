use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use boxd_domain::project::{CacheNamespaceRecord, CacheObjectRecord};
use boxd_foundation::sccache::{
    canonical_branch_prefix, generate_cache_credentials, is_protected_prefix,
    parse_protected_prefixes_env, sanitize_project_slug, sign_sigv4_headers, uri_encode,
};
use boxd_store::BoxdStore;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

use crate::{AppState, AuthPrincipal, check_project_access, emit_event, extract_owner_header, require_admin};

pub const DEFAULT_CACHE_BUCKET: &str = "boxd-sccache";
pub const DEFAULT_CACHE_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB
pub const DEFAULT_CACHE_TARGET_RATIO: f64 = 0.85;
const UPSTREAM_HTTP_TIMEOUT_SECS: u64 = 30;
const MAX_UPSTREAM_HEADER_BYTES: usize = 64 * 1024;

static EVICTION_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

fn eviction_mutex() -> &'static Mutex<()> {
    EVICTION_MUTEX.get_or_init(|| Mutex::new(()))
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// Configuration & Metrics
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct S3ProxyConfig {
    pub endpoint: String,
    pub access_key: Option<String>,
    pub secret_key: Option<String>,
    pub region: String,
    pub bucket: String,
    pub proxy_bind: Option<String>,
    pub proxy_endpoint: String,
    pub max_bytes: u64,
    pub target_ratio: f64,
    pub target_bytes_override: Option<u64>,
    pub max_objects: Option<u64>,
    pub protected_prefixes: Vec<String>,
}

impl std::fmt::Debug for S3ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3ProxyConfig")
            .field("endpoint", &self.endpoint)
            .field("access_key", &self.access_key.as_ref().map(|_| "[REDACTED]"))
            .field("secret_key", &self.secret_key.as_ref().map(|_| "[REDACTED]"))
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("proxy_bind", &self.proxy_bind)
            .field("proxy_endpoint", &self.proxy_endpoint)
            .field("max_bytes", &self.max_bytes)
            .field("target_ratio", &self.target_ratio)
            .field("target_bytes_override", &self.target_bytes_override)
            .field("max_objects", &self.max_objects)
            .field("protected_prefixes", &self.protected_prefixes)
            .finish()
    }
}

impl Default for S3ProxyConfig {
    fn default() -> Self {
        Self {
            endpoint: "http://172.16.0.1:9000".to_string(),
            access_key: None,
            secret_key: None,
            region: "us-east-1".to_string(),
            bucket: DEFAULT_CACHE_BUCKET.to_string(),
            proxy_bind: None,
            proxy_endpoint: "http://172.16.0.1:9002".to_string(),
            max_bytes: DEFAULT_CACHE_MAX_BYTES,
            target_ratio: DEFAULT_CACHE_TARGET_RATIO,
            target_bytes_override: None,
            max_objects: None,
            protected_prefixes: parse_protected_prefixes_env(None),
        }
    }
}

impl S3ProxyConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("BOXD_RUSTFS_ENDPOINT") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                cfg.endpoint = trimmed.trim_end_matches('/').to_string();
            }
        }
        cfg.access_key = std::env::var("BOXD_RUSTFS_ACCESS_KEY")
            .ok()
            .or_else(|| std::env::var("RUSTFS_ACCESS_KEY").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        cfg.secret_key = std::env::var("BOXD_RUSTFS_SECRET_KEY")
            .ok()
            .or_else(|| std::env::var("RUSTFS_SECRET_KEY").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Ok(v) = std::env::var("BOXD_RUSTFS_REGION") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                cfg.region = trimmed.to_string();
            }
        }
        if let Ok(v) = std::env::var("BOXD_SCCACHE_BUCKET") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                cfg.bucket = trimmed.to_string();
            }
        }
        cfg.proxy_bind = std::env::var("BOXD_SCCACHE_PROXY_BIND")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Ok(v) = std::env::var("BOXD_SCCACHE_PROXY_ENDPOINT") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                cfg.proxy_endpoint = trimmed.trim_end_matches('/').to_string();
            }
        } else if let Some(ref bind) = cfg.proxy_bind {
            cfg.proxy_endpoint = if bind.starts_with("http://") || bind.starts_with("https://") {
                bind.trim_end_matches('/').to_string()
            } else {
                format!("http://{bind}")
            };
        }
        if let Some(v) = std::env::var("BOXD_SCCACHE_MAX_BYTES")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
        {
            cfg.max_bytes = v;
        }
        if let Some(v) = std::env::var("BOXD_SCCACHE_TARGET_RATIO")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&r| r > 0.0 && r <= 1.0)
        {
            cfg.target_ratio = v;
        }
        cfg.target_bytes_override = std::env::var("BOXD_SCCACHE_TARGET_BYTES")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&n| n > 0);
        cfg.max_objects = std::env::var("BOXD_SCCACHE_MAX_OBJECTS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&n| n > 0);
        cfg.protected_prefixes = parse_protected_prefixes_env(
            std::env::var("BOXD_SCCACHE_PROTECTED_PREFIXES").ok().as_deref(),
        );
        cfg
    }

    pub fn effective_target_bytes(&self) -> u64 {
        let ratio_target = ((self.max_bytes as f64) * self.target_ratio.clamp(0.05, 1.0)) as u64;
        self.target_bytes_override
            .unwrap_or(ratio_target)
            .min(self.max_bytes)
    }
}

#[derive(Debug, Default)]
pub struct CacheProxyMetrics {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub puts: AtomicU64,
    pub denied: AtomicU64,
    pub fallback_hits: AtomicU64,
    pub evictions: AtomicU64,
}

impl CacheProxyMetrics {
    pub fn snapshot(&self) -> Value {
        json!({
            "hits": self.hits.load(Ordering::Relaxed),
            "misses": self.misses.load(Ordering::Relaxed),
            "puts": self.puts.load(Ordering::Relaxed),
            "denied": self.denied.load(Ordering::Relaxed),
            "fallbackHits": self.fallback_hits.load(Ordering::Relaxed),
            "evictions": self.evictions.load(Ordering::Relaxed),
        })
    }
}

// ---------------------------------------------------------------------------
// S3 Backend Trait, Rustfs HTTP/1.1 Client, and In-Memory Test Backend
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct S3ObjectMeta {
    pub key: String,
    pub size_bytes: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct S3ListObjectsResult {
    pub objects: Vec<S3ObjectMeta>,
    pub common_prefixes: Vec<String>,
    pub is_truncated: bool,
    pub next_continuation_token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct S3ObjectData {
    pub body: Vec<u8>,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug, Clone)]
pub struct S3HeadObjectResult {
    pub content_length: u64,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

pub trait S3Backend: Send + Sync {
    fn head_bucket<'a>(&'a self, bucket: &'a str) -> BoxFuture<'a, anyhow::Result<bool>>;
    fn list_objects_v2<'a>(
        &'a self,
        bucket: &'a str,
        prefix: Option<&'a str>,
        continuation_token: Option<&'a str>,
        max_keys: Option<u32>,
    ) -> BoxFuture<'a, anyhow::Result<S3ListObjectsResult>>;
    fn get_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<S3ObjectData>>>;
    fn head_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<S3HeadObjectResult>>>;
    fn put_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
        body: Vec<u8>,
        content_type: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>>;
    fn delete_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<bool>>;
}

#[derive(Clone, Debug)]
pub enum S3Client {
    Rustfs(Arc<RustfsHttpClient>),
    Memory(Arc<InMemoryS3Store>),
}

impl S3Client {
    pub fn memory() -> Self {
        Self::Memory(Arc::new(InMemoryS3Store::new()))
    }

    pub fn from_config(cfg: &S3ProxyConfig) -> anyhow::Result<Self> {
        let client = RustfsHttpClient::from_config(cfg)?;
        Ok(Self::Rustfs(Arc::new(client)))
    }
}

impl S3Backend for S3Client {
    fn head_bucket<'a>(&'a self, bucket: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
        match self {
            Self::Rustfs(c) => c.head_bucket(bucket),
            Self::Memory(m) => m.head_bucket(bucket),
        }
    }

    fn list_objects_v2<'a>(
        &'a self,
        bucket: &'a str,
        prefix: Option<&'a str>,
        continuation_token: Option<&'a str>,
        max_keys: Option<u32>,
    ) -> BoxFuture<'a, anyhow::Result<S3ListObjectsResult>> {
        match self {
            Self::Rustfs(c) => c.list_objects_v2(bucket, prefix, continuation_token, max_keys),
            Self::Memory(m) => m.list_objects_v2(bucket, prefix, continuation_token, max_keys),
        }
    }

    fn get_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<S3ObjectData>>> {
        match self {
            Self::Rustfs(c) => c.get_object(bucket, key),
            Self::Memory(m) => m.get_object(bucket, key),
        }
    }

    fn head_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<S3HeadObjectResult>>> {
        match self {
            Self::Rustfs(c) => c.head_object(bucket, key),
            Self::Memory(m) => m.head_object(bucket, key),
        }
    }

    fn put_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
        body: Vec<u8>,
        content_type: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
        match self {
            Self::Rustfs(c) => c.put_object(bucket, key, body, content_type),
            Self::Memory(m) => m.put_object(bucket, key, body, content_type),
        }
    }

    fn delete_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<bool>> {
        match self {
            Self::Rustfs(c) => c.delete_object(bucket, key),
            Self::Memory(m) => m.delete_object(bucket, key),
        }
    }
}

/// Lightweight HTTP/1.1 + AWS SigV4 client for `rustfs` over `tokio::net::TcpStream`.
pub struct RustfsHttpClient {
    addr: String,
    host_header: String,
    base_path: String,
    access_key: Option<String>,
    secret_key: Option<String>,
    region: String,
}

impl std::fmt::Debug for RustfsHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustfsHttpClient")
            .field("addr", &self.addr)
            .field("host_header", &self.host_header)
            .field("base_path", &self.base_path)
            .field("access_key", &self.access_key.as_ref().map(|_| "[REDACTED]"))
            .field("secret_key", &self.secret_key.as_ref().map(|_| "[REDACTED]"))
            .field("region", &self.region)
            .finish()
    }
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl RustfsHttpClient {
    pub fn from_config(cfg: &S3ProxyConfig) -> anyhow::Result<Self> {
        Self::new(
            &cfg.endpoint,
            cfg.access_key.clone(),
            cfg.secret_key.clone(),
            &cfg.region,
        )
    }

    pub fn new(
        endpoint: &str,
        access_key: Option<String>,
        secret_key: Option<String>,
        region: &str,
    ) -> anyhow::Result<Self> {
        let trimmed = endpoint.trim().trim_end_matches('/');
        let rest = if let Some(r) = trimmed.strip_prefix("http://") {
            r
        } else if trimmed.starts_with("https://") {
            anyhow::bail!("RustfsHttpClient supports plain http:// endpoints (got https://)");
        } else {
            trimmed
        };
        let (host_port, base_path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/').to_string()),
            None => (rest, String::new()),
        };
        if host_port.is_empty() {
            anyhow::bail!("invalid rustfs endpoint '{endpoint}'");
        }
        let addr = if host_port.contains(':') {
            host_port.to_string()
        } else {
            format!("{host_port}:80")
        };
        Ok(Self {
            addr,
            host_header: host_port.to_string(),
            base_path,
            access_key,
            secret_key,
            region: region.to_string(),
        })
    }

    fn build_object_path(&self, bucket: &str, key: Option<&str>) -> String {
        let b_enc = uri_encode(bucket.trim_matches('/'), true);
        let mut path = format!("{}/{}", self.base_path, b_enc);
        if let Some(k) = key {
            let trimmed = k.trim_start_matches('/');
            let k_enc = uri_encode(trimmed, false);
            path.push('/');
            path.push_str(&k_enc);
        }
        if !path.starts_with('/') {
            format!("/{path}")
        } else {
            path
        }
    }

    async fn send_request(
        &self,
        method: &str,
        raw_path: &str,
        raw_query: &str,
        extra_headers: &[(String, String)],
        payload: &[u8],
        require_auth: bool,
    ) -> anyhow::Result<HttpResponse> {
        let mut headers_to_send: Vec<(String, String)> = Vec::new();
        headers_to_send.push(("Host".to_string(), self.host_header.clone()));
        headers_to_send.push(("Connection".to_string(), "close".to_string()));
        for (k, v) in extra_headers {
            headers_to_send.push((k.clone(), v.clone()));
        }
        if !payload.is_empty() || method == "PUT" || method == "POST" {
            headers_to_send.push(("Content-Length".to_string(), payload.len().to_string()));
        }

        if let (Some(ak), Some(sk)) = (&self.access_key, &self.secret_key) {
            let amz_date = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
            let signed = sign_sigv4_headers(
                method,
                raw_path,
                raw_query,
                &self.host_header,
                extra_headers,
                payload,
                false,
                ak,
                sk,
                &self.region,
                "s3",
                &amz_date,
            )?;
            for (k, v) in signed {
                headers_to_send.push((k, v));
            }
        } else if require_auth {
            anyhow::bail!("rustfs credentials not configured for authenticated S3 operation");
        }

        let target = if raw_query.is_empty() {
            raw_path.to_string()
        } else {
            format!("{raw_path}?{raw_query}")
        };

        let mut raw_req = format!("{method} {target} HTTP/1.1\r\n");
        for (k, v) in &headers_to_send {
            raw_req.push_str(k);
            raw_req.push_str(": ");
            raw_req.push_str(v);
            raw_req.push_str("\r\n");
        }
        raw_req.push_str("\r\n");

        let is_head = method.eq_ignore_ascii_case("HEAD");
        let addr = self.addr.clone();
        let req_bytes = raw_req.into_bytes();
        let payload_vec = payload.to_vec();

        tokio::time::timeout(Duration::from_secs(UPSTREAM_HTTP_TIMEOUT_SECS), async move {
            let mut stream = TcpStream::connect(&addr).await?;
            stream.write_all(&req_bytes).await?;
            if !payload_vec.is_empty() {
                stream.write_all(&payload_vec).await?;
            }
            stream.flush().await?;
            read_http_response(&mut stream, is_head).await
        })
        .await
        .map_err(|_| anyhow::anyhow!("upstream S3 request timed out ({method} {raw_path})"))?
    }
}

impl S3Backend for RustfsHttpClient {
    fn head_bucket<'a>(&'a self, bucket: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            let path = self.build_object_path(bucket, None);
            let resp = self.send_request("HEAD", &path, "", &[], &[], false).await?;
            match resp.status {
                200..=299 => Ok(true),
                404 => Ok(false),
                code => anyhow::bail!("upstream HEAD bucket returned HTTP {code}"),
            }
        })
    }

    fn list_objects_v2<'a>(
        &'a self,
        bucket: &'a str,
        prefix: Option<&'a str>,
        continuation_token: Option<&'a str>,
        max_keys: Option<u32>,
    ) -> BoxFuture<'a, anyhow::Result<S3ListObjectsResult>> {
        Box::pin(async move {
            let path = self.build_object_path(bucket, None);
            let mut q_parts = vec!["list-type=2".to_string()];
            if let Some(p) = prefix.filter(|s| !s.is_empty()) {
                q_parts.push(format!("prefix={}", uri_encode(p, true)));
            }
            if let Some(tok) = continuation_token.filter(|s| !s.is_empty()) {
                q_parts.push(format!("continuation-token={}", uri_encode(tok, true)));
            }
            if let Some(mk) = max_keys {
                q_parts.push(format!("max-keys={}", mk.clamp(1, 1000)));
            }
            let query = q_parts.join("&");
            let resp = self.send_request("GET", &path, &query, &[], &[], false).await?;
            if !(200..300).contains(&resp.status) {
                let err_txt = String::from_utf8_lossy(&resp.body);
                anyhow::bail!(
                    "upstream ListObjectsV2 failed (HTTP {}): {}",
                    resp.status,
                    err_txt.chars().take(240).collect::<String>()
                );
            }
            let xml = String::from_utf8_lossy(&resp.body);
            Ok(parse_list_objects_v2_xml(&xml))
        })
    }

    fn get_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<S3ObjectData>>> {
        Box::pin(async move {
            let path = self.build_object_path(bucket, Some(key));
            let resp = self.send_request("GET", &path, "", &[], &[], false).await?;
            match resp.status {
                200..=299 => Ok(Some(S3ObjectData {
                    body: resp.body,
                    content_type: resp.headers.get("content-type").cloned(),
                    etag: resp.headers.get("etag").cloned(),
                    last_modified: resp.headers.get("last-modified").cloned(),
                })),
                404 => Ok(None),
                code => anyhow::bail!("upstream GET object returned HTTP {code}"),
            }
        })
    }

    fn head_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<S3HeadObjectResult>>> {
        Box::pin(async move {
            let path = self.build_object_path(bucket, Some(key));
            let resp = self.send_request("HEAD", &path, "", &[], &[], false).await?;
            match resp.status {
                200..=299 => {
                    let content_length = resp
                        .headers
                        .get("content-length")
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .unwrap_or(0);
                    Ok(Some(S3HeadObjectResult {
                        content_length,
                        content_type: resp.headers.get("content-type").cloned(),
                        etag: resp.headers.get("etag").cloned(),
                        last_modified: resp.headers.get("last-modified").cloned(),
                    }))
                }
                404 => Ok(None),
                code => anyhow::bail!("upstream HEAD object returned HTTP {code}"),
            }
        })
    }

    fn put_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
        body: Vec<u8>,
        content_type: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
        Box::pin(async move {
            let path = self.build_object_path(bucket, Some(key));
            let mut extra = Vec::new();
            if let Some(ct) = content_type.filter(|s| !s.trim().is_empty()) {
                extra.push(("content-type".to_string(), ct.to_string()));
            }
            let resp = self
                .send_request("PUT", &path, "", &extra, &body, true)
                .await?;
            if !(200..300).contains(&resp.status) {
                let err_txt = String::from_utf8_lossy(&resp.body);
                anyhow::bail!(
                    "upstream PUT object failed (HTTP {}): {}",
                    resp.status,
                    err_txt.chars().take(240).collect::<String>()
                );
            }
            Ok(resp.headers.get("etag").cloned())
        })
    }

    fn delete_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            let path = self.build_object_path(bucket, Some(key));
            let resp = self
                .send_request("DELETE", &path, "", &[], &[], true)
                .await?;
            match resp.status {
                200..=299 => Ok(true),
                404 => Ok(false),
                code => {
                    let err_txt = String::from_utf8_lossy(&resp.body);
                    anyhow::bail!(
                        "upstream DELETE object failed (HTTP {}): {}",
                        code,
                        err_txt.chars().take(240).collect::<String>()
                    );
                }
            }
        })
    }
}

async fn read_http_response(stream: &mut TcpStream, is_head: bool) -> anyhow::Result<HttpResponse> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_UPSTREAM_HEADER_BYTES {
            anyhow::bail!("upstream HTTP headers exceeded {MAX_UPSTREAM_HEADER_BYTES} bytes");
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            anyhow::bail!("unexpected EOF reading upstream HTTP response headers");
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_bytes = &buf[..header_end];
    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|_| anyhow::anyhow!("upstream HTTP response headers are not valid UTF-8"))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty upstream HTTP status line"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid upstream HTTP status line: {status_line}"))?;

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if is_head || status == 204 || status == 304 || (100..200).contains(&status) {
        return Ok(HttpResponse {
            status,
            headers,
            body: Vec::new(),
        });
    }

    let mut body_buf = buf[header_end + 4..].to_vec();
    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);

    let body = if is_chunked {
        loop {
            match decode_chunked_body(&body_buf) {
                Ok(Some(decoded)) => break decoded,
                Ok(None) => {
                    let n = stream.read(&mut tmp).await?;
                    if n == 0 {
                        anyhow::bail!("unexpected EOF while reading chunked upstream response");
                    }
                    body_buf.extend_from_slice(&tmp[..n]);
                }
                Err(e) => return Err(e),
            }
        }
    } else if let Some(cl) = headers
        .get("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        while body_buf.len() < cl {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                anyhow::bail!(
                    "unexpected EOF reading upstream body (expected {cl} bytes, got {})",
                    body_buf.len()
                );
            }
            body_buf.extend_from_slice(&tmp[..n]);
        }
        body_buf.truncate(cl);
        body_buf
    } else {
        loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            body_buf.extend_from_slice(&tmp[..n]);
        }
        body_buf
    };

    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Decodes an HTTP/1.1 `Transfer-Encoding: chunked` body.
/// Returns `Ok(None)` when more bytes are needed from the TCP stream.
pub fn decode_chunked_body(raw: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(crlf_rel) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + crlf_rel])
            .map_err(|_| anyhow::anyhow!("invalid UTF-8 in chunk size line"))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| anyhow::anyhow!("invalid chunk size '{size_hex}'"))?;
        pos += crlf_rel + 2;

        if chunk_len == 0 {
            // Consume optional trailers + final CRLF if already present, or at least wait for final CRLF.
            if pos + 2 <= raw.len() && &raw[pos..pos + 2] == b"\r\n" {
                return Ok(Some(out));
            }
            if raw[pos..].windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(Some(out));
            }
            return Ok(None);
        }

        if pos + chunk_len + 2 > raw.len() {
            return Ok(None);
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        if &raw[pos + chunk_len..pos + chunk_len + 2] != b"\r\n" {
            anyhow::bail!("missing CRLF after chunk payload");
        }
        pos += chunk_len + 2;
    }
}

pub fn parse_list_objects_v2_xml(xml: &str) -> S3ListObjectsResult {
    let mut out = S3ListObjectsResult::default();
    if let Some(trunc) = extract_xml_tag(xml, "IsTruncated") {
        out.is_truncated = trunc.trim().eq_ignore_ascii_case("true");
    }
    out.next_continuation_token = extract_xml_tag(xml, "NextContinuationToken")
        .map(|s| xml_unescape(s.trim()))
        .filter(|s| !s.is_empty());

    for block in extract_xml_blocks(xml, "Contents") {
        let Some(key) = extract_xml_tag(block, "Key").map(|s| xml_unescape(&s)) else {
            continue;
        };
        let size_bytes = extract_xml_tag(block, "Size")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let etag = extract_xml_tag(block, "ETag")
            .map(|s| xml_unescape(s.trim()))
            .filter(|s| !s.is_empty());
        let last_modified = extract_xml_tag(block, "LastModified")
            .map(|s| xml_unescape(s.trim()))
            .filter(|s| !s.is_empty());
        out.objects.push(S3ObjectMeta {
            key,
            size_bytes,
            etag,
            last_modified,
            content_type: None,
        });
    }

    for block in extract_xml_blocks(xml, "CommonPrefixes") {
        if let Some(p) = extract_xml_tag(block, "Prefix").map(|s| xml_unescape(&s)) {
            if !p.is_empty() {
                out.common_prefixes.push(p);
            }
        }
    }

    out
}

fn extract_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut res = Vec::new();
    let mut cursor = 0usize;
    while let Some(start_rel) = xml[cursor..].find(&open) {
        let content_start = cursor + start_rel + open.len();
        let Some(end_rel) = xml[content_start..].find(&close) else {
            break;
        };
        res.push(&xml[content_start..content_start + end_rel]);
        cursor = content_start + end_rel + close.len();
    }
    res
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_string())
}

fn xml_unescape(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

// ---------------------------------------------------------------------------
// In-Memory S3 Store (Zero-Network Testing Backend)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StoredS3Object {
    body: Vec<u8>,
    content_type: Option<String>,
    etag: String,
    last_modified: String,
}

#[derive(Debug, Default)]
pub struct InMemoryS3Store {
    buckets: RwLock<BTreeMap<String, BTreeMap<String, StoredS3Object>>>,
}

impl InMemoryS3Store {
    pub fn new() -> Self {
        let mut map = BTreeMap::new();
        map.insert(DEFAULT_CACHE_BUCKET.to_string(), BTreeMap::new());
        Self {
            buckets: RwLock::new(map),
        }
    }

    pub async fn ensure_bucket(&self, bucket: &str) {
        let mut guard = self.buckets.write().await;
        guard.entry(bucket.to_string()).or_default();
    }
}

impl S3Backend for InMemoryS3Store {
    fn head_bucket<'a>(&'a self, bucket: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            let guard = self.buckets.read().await;
            Ok(guard.contains_key(bucket))
        })
    }

    fn list_objects_v2<'a>(
        &'a self,
        bucket: &'a str,
        prefix: Option<&'a str>,
        continuation_token: Option<&'a str>,
        max_keys: Option<u32>,
    ) -> BoxFuture<'a, anyhow::Result<S3ListObjectsResult>> {
        Box::pin(async move {
            let guard = self.buckets.read().await;
            let Some(objs) = guard.get(bucket) else {
                return Ok(S3ListObjectsResult::default());
            };
            let pref = prefix.unwrap_or("");
            let limit = max_keys.unwrap_or(1000).clamp(1, 1000) as usize;
            let mut matching: Vec<S3ObjectMeta> = objs
                .iter()
                .filter(|(k, _)| k.starts_with(pref))
                .filter(|(k, _)| {
                    continuation_token
                        .filter(|t| !t.is_empty())
                        .map(|t| k.as_str() > t)
                        .unwrap_or(true)
                })
                .map(|(k, v)| S3ObjectMeta {
                    key: k.clone(),
                    size_bytes: v.body.len() as u64,
                    etag: Some(v.etag.clone()),
                    last_modified: Some(v.last_modified.clone()),
                    content_type: v.content_type.clone(),
                })
                .collect();
            let is_truncated = matching.len() > limit;
            if is_truncated {
                matching.truncate(limit);
            }
            let next_continuation_token = if is_truncated {
                matching.last().map(|m| m.key.clone())
            } else {
                None
            };
            Ok(S3ListObjectsResult {
                objects: matching,
                common_prefixes: Vec::new(),
                is_truncated,
                next_continuation_token,
            })
        })
    }

    fn get_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<S3ObjectData>>> {
        Box::pin(async move {
            let guard = self.buckets.read().await;
            Ok(guard.get(bucket).and_then(|b| b.get(key)).map(|o| S3ObjectData {
                body: o.body.clone(),
                content_type: o.content_type.clone(),
                etag: Some(o.etag.clone()),
                last_modified: Some(o.last_modified.clone()),
            }))
        })
    }

    fn head_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<S3HeadObjectResult>>> {
        Box::pin(async move {
            let guard = self.buckets.read().await;
            Ok(guard.get(bucket).and_then(|b| b.get(key)).map(|o| S3HeadObjectResult {
                content_length: o.body.len() as u64,
                content_type: o.content_type.clone(),
                etag: Some(o.etag.clone()),
                last_modified: Some(o.last_modified.clone()),
            }))
        })
    }

    fn put_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
        body: Vec<u8>,
        content_type: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
        Box::pin(async move {
            let digest = boxd_foundation::sccache::sha256_hex(&body);
            let etag = format!("\"{}\"", &digest[..32]);
            let last_modified = Utc::now().to_rfc2822();
            let mut guard = self.buckets.write().await;
            let b = guard.entry(bucket.to_string()).or_default();
            b.insert(
                key.to_string(),
                StoredS3Object {
                    body,
                    content_type: content_type.map(|s| s.to_string()),
                    etag: etag.clone(),
                    last_modified,
                },
            );
            Ok(Some(etag))
        })
    }

    fn delete_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            let mut guard = self.buckets.write().await;
            let removed = guard
                .get_mut(bucket)
                .map(|b| b.remove(key).is_some())
                .unwrap_or(false);
            Ok(removed)
        })
    }
}

// ---------------------------------------------------------------------------
// Shared LRU Eviction & Upstream S3 Inventory Sync
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct EvictOptions {
    pub dry_run: bool,
    pub namespace_id: Option<String>,
    pub max_bytes: Option<u64>,
    pub include_protected: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EvictionResult {
    pub dry_run: bool,
    pub scope: String,
    pub before_bytes: u64,
    pub before_objects: u64,
    pub target_bytes: u64,
    pub after_bytes: u64,
    pub after_objects: u64,
    pub evicted_count: u64,
    pub evicted_bytes: u64,
    pub evicted_keys: Vec<String>,
}

/// Runs LRU eviction under a process-local async mutex.
/// - Never automatically evicts `protected == true` objects (`include_protected` is honored only when explicitly requested by admin).
/// - Enforces per-namespace `max_bytes` (when `namespace_id` is given) or global `max_bytes` / `max_objects` down to `target_bytes`.
pub async fn run_lru_eviction(
    store: &BoxdStore,
    s3: &S3Client,
    cfg: &S3ProxyConfig,
    opts: EvictOptions,
) -> anyhow::Result<EvictionResult> {
    let _guard = eviction_mutex().lock().await;
    run_lru_eviction_inner(store, s3, cfg, opts).await
}

/// Serialized automatic eviction trigger used after `PUT`:
/// acquires `eviction_mutex()` so concurrent `PUT`s serialize their post-PUT
/// threshold check and eviction cleanly without missing bursts.
pub async fn try_auto_lru_eviction(
    store: &BoxdStore,
    s3: &S3Client,
    cfg: &S3ProxyConfig,
    namespace_id: Option<&str>,
) -> anyhow::Result<Option<EvictionResult>> {
    let _guard = eviction_mutex().lock().await;
    let mut total_evicted = EvictionResult {
        dry_run: false,
        scope: "auto".to_string(),
        ..Default::default()
    };
    let mut ran = false;

    if let Some(ns_id) = namespace_id {
        if let Some(ns) = store.get_cache_namespace(ns_id).await? {
            if let Some(ns_max) = ns.max_bytes {
                let (used_bytes, used_objs) = store.namespace_cache_usage(ns_id).await?;
                if used_bytes > ns_max {
                    let target = ((ns_max as f64) * cfg.target_ratio.clamp(0.1, 1.0)) as u64;
                    let r = run_lru_eviction_inner(
                        store,
                        s3,
                        cfg,
                        EvictOptions {
                            dry_run: false,
                            namespace_id: Some(ns_id.to_string()),
                            max_bytes: Some(target.min(ns_max)),
                            include_protected: false,
                        },
                    )
                    .await?;
                    ran = true;
                    total_evicted.before_bytes = used_bytes;
                    total_evicted.before_objects = used_objs;
                    total_evicted.after_bytes = r.after_bytes;
                    total_evicted.after_objects = r.after_objects;
                    total_evicted.evicted_count += r.evicted_count;
                    total_evicted.evicted_bytes += r.evicted_bytes;
                    total_evicted.evicted_keys.extend(r.evicted_keys);
                }
            }
        }
    }

    let stats = store.cache_stats().await?;
    let over_bytes = stats.total_bytes > cfg.max_bytes;
    let over_objs = cfg
        .max_objects
        .map(|lim| stats.object_count > lim)
        .unwrap_or(false);
    if over_bytes || over_objs {
        let r = run_lru_eviction_inner(
            store,
            s3,
            cfg,
            EvictOptions {
                dry_run: false,
                namespace_id: None,
                max_bytes: Some(cfg.effective_target_bytes()),
                include_protected: false,
            },
        )
        .await?;
        ran = true;
        total_evicted.before_bytes = r.before_bytes;
        total_evicted.before_objects = r.before_objects;
        total_evicted.target_bytes = r.target_bytes;
        total_evicted.after_bytes = r.after_bytes;
        total_evicted.after_objects = r.after_objects;
        total_evicted.evicted_count += r.evicted_count;
        total_evicted.evicted_bytes += r.evicted_bytes;
        total_evicted.evicted_keys.extend(r.evicted_keys);
    }

    if ran {
        Ok(Some(total_evicted))
    } else {
        Ok(None)
    }
}

async fn run_lru_eviction_inner(
    store: &BoxdStore,
    s3: &S3Client,
    cfg: &S3ProxyConfig,
    opts: EvictOptions,
) -> anyhow::Result<EvictionResult> {
    let (before_bytes, before_objects, target_bytes, max_objects_cap, scope) =
        if let Some(ref ns_id) = opts.namespace_id {
            let (used_bytes, used_objs) = store.namespace_cache_usage(ns_id).await?;
            let target = match opts.max_bytes {
                Some(m) => m,
                None => match store.get_cache_namespace(ns_id).await? {
                    Some(ns) => ns
                        .max_bytes
                        .map(|m| ((m as f64) * cfg.target_ratio.clamp(0.1, 1.0)) as u64)
                        .unwrap_or(0),
                    None => 0,
                },
            };
            (used_bytes, used_objs, target, None, ns_id.clone())
        } else {
            let stats = store.cache_stats().await?;
            let target = opts.max_bytes.unwrap_or_else(|| cfg.effective_target_bytes());
            (
                stats.total_bytes,
                stats.object_count,
                target,
                cfg.max_objects,
                "global".to_string(),
            )
        };

    let mut cur_bytes = before_bytes;
    let mut cur_objects = before_objects;
    let need_evict = |bytes: u64, objs: u64| -> bool {
        bytes > target_bytes || max_objects_cap.map(|lim| objs > lim).unwrap_or(false)
    };

    if !need_evict(cur_bytes, cur_objects) {
        return Ok(EvictionResult {
            dry_run: opts.dry_run,
            scope,
            before_bytes,
            before_objects,
            target_bytes,
            after_bytes: cur_bytes,
            after_objects: cur_objects,
            evicted_count: 0,
            evicted_bytes: 0,
            evicted_keys: Vec::new(),
        });
    }

    let candidates = store
        .list_lru_evictable_cache_objects(
            opts.namespace_id.as_deref(),
            opts.include_protected,
            50_000,
        )
        .await?;

    let mut evicted_keys = Vec::new();
    let mut deleted_db_keys = Vec::new();
    let mut evicted_bytes = 0u64;

    for obj in candidates {
        if !need_evict(cur_bytes, cur_objects) {
            break;
        }
        if !opts.include_protected && obj.protected {
            continue;
        }
        if !opts.dry_run {
            match s3.delete_object(&obj.bucket, &obj.object_key).await {
                Ok(_) => {
                    deleted_db_keys.push(obj.object_key.clone());
                }
                Err(e) => {
                    tracing::warn!(key = %obj.object_key, error = %e, "failed to delete object from S3 during LRU eviction");
                    continue;
                }
            }
        }
        cur_bytes = cur_bytes.saturating_sub(obj.size_bytes);
        cur_objects = cur_objects.saturating_sub(1);
        evicted_bytes = evicted_bytes.saturating_add(obj.size_bytes);
        evicted_keys.push(obj.object_key);
    }

    if !opts.dry_run && !deleted_db_keys.is_empty() {
        store.delete_cache_objects(&deleted_db_keys).await?;
    }

    Ok(EvictionResult {
        dry_run: opts.dry_run,
        scope,
        before_bytes,
        before_objects,
        target_bytes,
        after_bytes: cur_bytes,
        after_objects: cur_objects,
        evicted_count: evicted_keys.len() as u64,
        evicted_bytes,
        evicted_keys,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncResult {
    pub bucket: String,
    pub scanned_objects: u64,
    pub upserted_objects: u64,
    pub removed_stale_objects: u64,
    pub total_bytes: u64,
    pub protected_bytes: u64,
    pub evictable_bytes: u64,
}

fn infer_project_branch_from_key(key: &str) -> (Option<String>, Option<String>) {
    let trimmed = key.trim_start_matches('/');
    let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 4 && parts[0] == "projects" && parts[2] == "branches" {
        return (Some(parts[1].to_string()), Some(parts[3].to_string()));
    }
    if !parts.is_empty() && parts[0] != "protected" && parts[0] != "warmup" {
        return (Some(parts[0].to_string()), None);
    }
    (None, None)
}

/// Scans upstream S3 (`rustfs` or in-memory store) via `ListObjectsV2` and reconciles
/// object metadata into SQLite `cache_objects`, tagging `protected` accurately.
pub async fn sync_s3_inventory(
    store: &BoxdStore,
    s3: &S3Client,
    cfg: &S3ProxyConfig,
) -> anyhow::Result<SyncResult> {
    let _guard = eviction_mutex().lock().await;
    let namespaces = store.list_cache_namespaces(None, true).await?;
    // Match longest prefix first so nested prefixes bind accurately.
    let mut ns_sorted = namespaces;
    ns_sorted.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));

    let mut token: Option<String> = None;
    let mut seen_keys = HashSet::new();
    let mut scanned = 0u64;
    let mut upserted = 0u64;
    let sync_started_at = Utc::now();

    loop {
        let page = s3
            .list_objects_v2(&cfg.bucket, None, token.as_deref(), Some(1000))
            .await?;
        for meta in page.objects {
            scanned += 1;
            seen_keys.insert(meta.key.clone());

            let matched_ns = ns_sorted.iter().find(|ns| meta.key.starts_with(&ns.prefix));
            let (inferred_proj, inferred_branch) = infer_project_branch_from_key(&meta.key);
            let existing = store.get_cache_object(&meta.key).await.ok().flatten();
            let parsed_last_mod = meta
                .last_modified
                .as_deref()
                .and_then(|s| {
                    DateTime::parse_from_rfc3339(s)
                        .or_else(|_| DateTime::parse_from_rfc2822(s))
                        .ok()
                })
                .map(|dt| dt.with_timezone(&Utc));

            let (last_accessed_at, created_at) = match existing {
                Some(ex) => (ex.last_accessed_at, ex.created_at),
                None => {
                    let ts = parsed_last_mod.unwrap_or(sync_started_at);
                    (ts, ts)
                }
            };

            let rec = CacheObjectRecord {
                object_key: meta.key.clone(),
                bucket: cfg.bucket.clone(),
                namespace_id: matched_ns.map(|n| n.id.clone()),
                project_id: matched_ns
                    .map(|n| n.project_id.clone())
                    .or(inferred_proj),
                branch: matched_ns
                    .map(|n| n.branch.clone())
                    .or(inferred_branch),
                owner: matched_ns.and_then(|n| n.owner.clone()),
                token_id: matched_ns.and_then(|n| n.token_id.clone()),
                size_bytes: meta.size_bytes,
                protected: is_protected_prefix(&meta.key, &cfg.protected_prefixes),
                last_accessed_at,
                created_at,
            };
            store.upsert_cache_object(&rec).await?;
            upserted += 1;
        }
        if !page.is_truncated {
            break;
        }
        token = page.next_continuation_token;
        if token.is_none() {
            break;
        }
    }

    // Remove SQLite rows in `cfg.bucket` that no longer exist upstream,
    // preserving rows created or accessed at/after `sync_started_at`.
    let mut stale = Vec::new();
    let existing_rows = store
        .list_lru_evictable_cache_objects(None, true, 50_000)
        .await?;
    for row in existing_rows {
        if row.bucket == cfg.bucket
            && !seen_keys.contains(&row.object_key)
            && row.created_at < sync_started_at
            && row.last_accessed_at < sync_started_at
        {
            stale.push(row.object_key);
        }
    }
    let removed = if stale.is_empty() {
        0
    } else {
        store.delete_cache_objects(&stale).await?
    };

    let stats = store.cache_stats().await?;
    Ok(SyncResult {
        bucket: cfg.bucket.clone(),
        scanned_objects: scanned,
        upserted_objects: upserted,
        removed_stale_objects: removed,
        total_bytes: stats.total_bytes,
        protected_bytes: stats.protected_bytes,
        evictable_bytes: stats.evictable_bytes,
    })
}

// ---------------------------------------------------------------------------
// Guest Environment Rendering & Provisioning Helper
// ---------------------------------------------------------------------------

fn sh_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

pub fn render_guest_sccache_env(
    proxy_endpoint: &str,
    bucket: &str,
    grant: &CacheNamespaceRecord,
) -> String {
    let rw_mode = if grant.writable { "READ_WRITE" } else { "READ_ONLY" };
    format!(
        "unset SCCACHE_S3_NO_CREDENTIALS\n\
         export SCCACHE_ENDPOINT={}\n\
         export SCCACHE_BUCKET={}\n\
         export SCCACHE_S3_KEY_PREFIX={}\n\
         export SCCACHE_S3_RW_MODE={rw_mode}\n\
         export AWS_ACCESS_KEY_ID={}\n\
         export AWS_SECRET_ACCESS_KEY={}\n\
         export AWS_REGION=us-east-1\n",
        sh_single_quote(proxy_endpoint),
        sh_single_quote(bucket),
        sh_single_quote(&grant.prefix),
        sh_single_quote(&grant.access_key),
        sh_single_quote(&grant.secret_key),
    )
}

/// Validates and creates a writable/RO branch `CacheNamespaceRecord` (reusable by `create_vm` and `POST /v1/cache/namespaces`).
#[allow(clippy::too_many_arguments)]
pub async fn create_cache_namespace_grant(
    store: &BoxdStore,
    cfg: &S3ProxyConfig,
    project_id: &str,
    branch: &str,
    writable: bool,
    allow_protected_write: bool,
    vm_id: Option<String>,
    owner: Option<String>,
    token_id: Option<String>,
    fallback_prefixes: Option<Vec<String>>,
    max_bytes: Option<u64>,
) -> Result<CacheNamespaceRecord, (StatusCode, Value)> {
    let proj_slug = sanitize_project_slug(project_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })))?;
    let prefix = canonical_branch_prefix(&proj_slug, branch)
        .map_err(|e| (StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })))?;

    if writable && !allow_protected_write && is_protected_prefix(&prefix, &cfg.protected_prefixes) {
        return Err((
            StatusCode::FORBIDDEN,
            json!({
                "error": "protected_cache_prefix",
                "prefix": prefix,
                "projectId": proj_slug,
                "branch": branch,
                "hint": "Protected branches/prefixes (e.g. main/master) are read-only by default; use a non-protected feature branch or admin allow_protected_write=true."
            }),
        ));
    }

    let fallbacks = match fallback_prefixes {
        Some(list) => list
            .into_iter()
            .map(|p| p.trim().trim_start_matches('/').to_string())
            .filter(|p| !p.is_empty() && !p.contains("..") && !p.contains('\\'))
            .map(|p| if p.ends_with('/') { p } else { format!("{p}/") })
            .collect(),
        None => vec![
            format!("{proj_slug}/"),
            format!("projects/{proj_slug}/branches/main/"),
        ],
    };

    let creds = generate_cache_credentials();
    let rec = CacheNamespaceRecord {
        id: format!("cns-{}", &Uuid::new_v4().simple().to_string()[..10]),
        project_id: proj_slug,
        branch: branch.trim().to_string(),
        prefix,
        vm_id,
        owner: owner.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        token_id,
        access_key: creds.access_key,
        secret_key: creds.secret_key,
        writable,
        allow_protected_write,
        fallback_prefixes: fallbacks,
        max_bytes,
        revoked_at: None,
        created_at: Utc::now(),
    };

    store
        .insert_cache_namespace(&rec)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;

    Ok(rec)
}

// ---------------------------------------------------------------------------
// Control-Plane Axum Route Handlers (/v1/cache/*)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct CacheNamespaceView {
    id: String,
    project_id: String,
    branch: String,
    prefix: String,
    vm_id: Option<String>,
    owner: Option<String>,
    token_id: Option<String>,
    access_key: String,
    writable: bool,
    allow_protected_write: bool,
    fallback_prefixes: Vec<String>,
    max_bytes: Option<u64>,
    revoked_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

impl From<CacheNamespaceRecord> for CacheNamespaceView {
    fn from(ns: CacheNamespaceRecord) -> Self {
        Self {
            id: ns.id,
            project_id: ns.project_id,
            branch: ns.branch,
            prefix: ns.prefix,
            vm_id: ns.vm_id,
            owner: ns.owner,
            token_id: ns.token_id,
            access_key: ns.access_key,
            writable: ns.writable,
            allow_protected_write: ns.allow_protected_write,
            fallback_prefixes: ns.fallback_prefixes,
            max_bytes: ns.max_bytes,
            revoked_at: ns.revoked_at,
            created_at: ns.created_at,
        }
    }
}

#[derive(Deserialize, Default)]
pub struct ListNamespacesQuery {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub include_revoked: bool,
}

#[derive(Deserialize)]
pub struct CreateCacheNamespaceRequest {
    pub project_id: String,
    pub branch: String,
    #[serde(default = "default_true")]
    pub writable: bool,
    #[serde(default)]
    pub allow_protected_write: bool,
    #[serde(default)]
    pub vm_id: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub fallback_prefixes: Option<Vec<String>>,
    #[serde(default)]
    pub max_bytes: Option<u64>,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize, Default)]
pub struct EvictCacheRequest {
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub namespace_id: Option<String>,
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub include_protected: bool,
}

pub async fn get_cache_stats(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> impl IntoResponse {
    if !principal.has_scope("read") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "token missing read scope" })),
        );
    }
    let mut stats = match state.store.cache_stats().await {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            );
        }
    };
    if let Some(proj) = principal.bound_project() {
        stats.by_project.retain(|p| p.scope == proj);
    }
    if let Some(owner) = principal.bound_owner() {
        stats.by_owner.retain(|o| o.scope == owner);
    }
    (
        StatusCode::OK,
        Json(json!({
            "bucket": state.cache_config.bucket,
            "proxy_endpoint": state.cache_config.proxy_endpoint,
            "max_bytes": state.cache_config.max_bytes,
            "target_bytes": state.cache_config.effective_target_bytes(),
            "target_ratio": state.cache_config.target_ratio,
            "max_objects": state.cache_config.max_objects,
            "protected_prefixes": state.cache_config.protected_prefixes,
            "total_bytes": stats.total_bytes,
            "object_count": stats.object_count,
            "protected_bytes": stats.protected_bytes,
            "evictable_bytes": stats.evictable_bytes,
            "by_project": stats.by_project,
            "by_namespace": stats.by_namespace,
            "by_owner": stats.by_owner,
            "by_token": stats.by_token,
            "proxy": state.cache_metrics.snapshot(),
        })),
    )
}

pub async fn list_cache_namespaces(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<ListNamespacesQuery>,
) -> impl IntoResponse {
    if !principal.has_scope("read") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "token missing read scope" })),
        );
    }
    if let Some(ref req_proj) = q.project_id {
        if let Err(err) = check_project_access(&principal, req_proj, "read") {
            return (err.0, Json(err.1));
        }
    }
    let proj_filter = q
        .project_id
        .as_deref()
        .or_else(|| principal.bound_project());
    let rows = match state
        .store
        .list_cache_namespaces(proj_filter, q.include_revoked)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            );
        }
    };
    let bound_owner = principal.bound_owner();
    let views: Vec<CacheNamespaceView> = rows
        .into_iter()
        .filter(|ns| {
            bound_owner
                .map(|o| ns.owner.as_deref() == Some(o))
                .unwrap_or(true)
        })
        .map(CacheNamespaceView::from)
        .collect();
    (StatusCode::OK, Json(json!({ "namespaces": views })))
}

pub async fn create_cache_namespace(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Json(req): Json<CreateCacheNamespaceRequest>,
) -> impl IntoResponse {
    if let Err(err) = check_project_access(&principal, &req.project_id, "write") {
        return (err.0, Json(err.1));
    }
    if req.allow_protected_write {
        if let Err(err) = require_admin(&principal) {
            return (err.0, Json(err.1));
        }
    }

    let mut owner = req
        .owner
        .clone()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let token_id = match &principal {
        AuthPrincipal::Admin => None,
        AuthPrincipal::Scoped(tok) => {
            if let Some(ref bound_owner) = tok.owner {
                if let Some(ref req_owner) = owner {
                    if req_owner != bound_owner {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({ "error": "token cannot create cache namespace for another owner" })),
                        );
                    }
                }
                owner = Some(bound_owner.clone());
            }
            Some(tok.id.clone())
        }
    };
    if owner.is_none() {
        owner = extract_owner_header(&headers);
    }

    let rec = match create_cache_namespace_grant(
        &state.store,
        &state.cache_config,
        &req.project_id,
        &req.branch,
        req.writable,
        req.allow_protected_write,
        req.vm_id.clone(),
        owner,
        token_id,
        req.fallback_prefixes,
        req.max_bytes,
    )
    .await
    {
        Ok(r) => r,
        Err((code, body)) => return (code, Json(body)),
    };

    let env_snippet = render_guest_sccache_env(
        &state.cache_config.proxy_endpoint,
        &state.cache_config.bucket,
        &rec,
    );

    // Best-effort: if granting to an existing running VM, inject /data/.boxd-sccache.env (0600) directly.
    let mut env_written = false;
    if let (Some(vm_id), Some(rt)) = (rec.vm_id.as_deref(), state.runtime.as_ref()) {
        if rt.client_for(vm_id).await.is_some() {
            if let Ok(()) = crate::write_guest_env_file_vsock(
                rt,
                vm_id,
                "/data/.boxd-sccache.env",
                &env_snippet,
            )
            .await
            {
                env_written = true;
            }
        }
    }

    emit_event(
        &state,
        "cache_namespace_created",
        json!({
            "id": rec.id,
            "project_id": rec.project_id,
            "branch": rec.branch,
            "prefix": rec.prefix,
            "writable": rec.writable,
            "vm_id": rec.vm_id,
            "owner": rec.owner,
            "env_written": env_written,
        }),
    );

    (
        StatusCode::CREATED,
        Json(json!({
            "id": rec.id,
            "project_id": rec.project_id,
            "branch": rec.branch,
            "prefix": rec.prefix,
            "vm_id": rec.vm_id,
            "owner": rec.owner,
            "token_id": rec.token_id,
            "access_key": rec.access_key,
            "secret_key": rec.secret_key,
            "bucket": state.cache_config.bucket,
            "proxy_endpoint": state.cache_config.proxy_endpoint,
            "writable": rec.writable,
            "allow_protected_write": rec.allow_protected_write,
            "fallback_prefixes": rec.fallback_prefixes,
            "max_bytes": rec.max_bytes,
            "created_at": rec.created_at,
            "env": env_snippet,
            "envWritten": env_written,
            "warning": "Store secret_key securely; plaintext is returned only once."
        })),
    )
}

pub async fn delete_cache_namespace(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let ns = match state.store.get_cache_namespace(&id).await {
        Ok(Some(n)) => n,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "cache namespace not found" })),
            );
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            );
        }
    };
    if let Err(err) = check_project_access(&principal, &ns.project_id, "write") {
        return (err.0, Json(err.1));
    }
    if let Some(bound_owner) = principal.bound_owner() {
        if ns.owner.as_deref() != Some(bound_owner) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "token not allowed to revoke this cache namespace" })),
            );
        }
    }
    match state.store.revoke_cache_namespace(&id).await {
        Ok(true) => {
            emit_event(
                &state,
                "cache_namespace_revoked",
                json!({ "id": id, "project_id": ns.project_id, "branch": ns.branch }),
            );
            (StatusCode::OK, Json(json!({ "id": id, "revoked": true })))
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "active cache namespace not found" })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

pub async fn evict_cache(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    body: Option<Json<EvictCacheRequest>>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
    let req = body.map(|b| b.0).unwrap_or_default();
    let opts = EvictOptions {
        dry_run: req.dry_run,
        namespace_id: req.namespace_id,
        max_bytes: req.max_bytes,
        include_protected: req.include_protected,
    };
    match run_lru_eviction(&state.store, &state.s3_backend, &state.cache_config, opts).await {
        Ok(res) => {
            if !res.dry_run && res.evicted_count > 0 {
                state
                    .cache_metrics
                    .evictions
                    .fetch_add(res.evicted_count, Ordering::Relaxed);
                emit_event(
                    &state,
                    "cache_evicted",
                    json!({
                        "scope": res.scope,
                        "evicted_count": res.evicted_count,
                        "evicted_bytes": res.evicted_bytes,
                        "after_bytes": res.after_bytes,
                    }),
                );
            }
            (StatusCode::OK, Json(json!(res)))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

pub async fn sync_cache(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
    match sync_s3_inventory(&state.store, &state.s3_backend, &state.cache_config).await {
        Ok(res) => {
            emit_event(
                &state,
                "cache_synced",
                json!({
                    "bucket": res.bucket,
                    "scanned_objects": res.scanned_objects,
                    "total_bytes": res.total_bytes,
                }),
            );
            (StatusCode::OK, Json(json!(res)))
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_objects_v2_xml_and_chunked_body() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>boxd-sccache</Name>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>tok%2F1&amp;2</NextContinuationToken>
  <Contents>
    <Key>medivhc-nexus-next/a/b&amp;c</Key>
    <LastModified>2026-12-24T00:00:00.000Z</LastModified>
    <ETag>&quot;abc123&quot;</ETag>
    <Size>4096</Size>
  </Contents>
  <CommonPrefixes>
    <Prefix>projects/</Prefix>
  </CommonPrefixes>
</ListBucketResult>"#;
        let parsed = parse_list_objects_v2_xml(xml);
        assert!(parsed.is_truncated);
        assert_eq!(parsed.next_continuation_token.as_deref(), Some("tok%2F1&2"));
        assert_eq!(parsed.objects.len(), 1);
        assert_eq!(parsed.objects[0].key, "medivhc-nexus-next/a/b&c");
        assert_eq!(parsed.objects[0].size_bytes, 4096);
        assert_eq!(parsed.objects[0].etag.as_deref(), Some("\"abc123\""));
        assert_eq!(parsed.common_prefixes, vec!["projects/"]);

        let chunked = b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n";
        let decoded = decode_chunked_body(chunked).unwrap().unwrap();
        assert_eq!(decoded, b"hello world");
        assert!(decode_chunked_body(b"5\r\nhel").unwrap().is_none());
    }

    #[tokio::test]
    async fn lru_eviction_preserves_protected_and_syncs_inventory() {
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();
        let s3 = S3Client::memory();
        let mut cfg = S3ProxyConfig::default();
        cfg.max_bytes = 500;
        cfg.target_ratio = 0.6; // target = 300

        s3.put_object(&cfg.bucket, "medivhc-nexus-next/main-obj", vec![1u8; 250], None)
            .await
            .unwrap();
        s3.put_object(
            &cfg.bucket,
            "projects/demo/branches/feat-1/old-obj",
            vec![2u8; 200],
            None,
        )
        .await
        .unwrap();
        s3.put_object(
            &cfg.bucket,
            "projects/demo/branches/feat-1/new-obj",
            vec![3u8; 200],
            None,
        )
        .await
        .unwrap();

        let sync_res = sync_s3_inventory(&store, &s3, &cfg).await.unwrap();
        assert_eq!(sync_res.scanned_objects, 3);
        assert_eq!(sync_res.protected_bytes, 250);
        assert_eq!(sync_res.evictable_bytes, 400);

        // Touch old-obj so new-obj becomes older LRU
        let now = Utc::now();
        store
            .touch_cache_object_access(
                "projects/demo/branches/feat-1/new-obj",
                now - chrono::Duration::minutes(5),
            )
            .await
            .unwrap();
        store
            .touch_cache_object_access("projects/demo/branches/feat-1/old-obj", now)
            .await
            .unwrap();

        let ev = run_lru_eviction(&store, &s3, &cfg, EvictOptions::default())
            .await
            .unwrap();
        // 650 total -> need <= 300; evicts new-obj (200) -> 450, then old-obj (200) -> 250; protected stays!
        assert_eq!(ev.evicted_count, 2);
        assert_eq!(ev.after_bytes, 250);
        assert!(
            s3.head_object(&cfg.bucket, "medivhc-nexus-next/main-obj")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            s3.head_object(&cfg.bucket, "projects/demo/branches/feat-1/new-obj")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn renders_guest_env_without_no_credentials() {
        let ns = CacheNamespaceRecord {
            id: "cns-1".into(),
            project_id: "demo".into(),
            branch: "feat/1".into(),
            prefix: "projects/demo/branches/feat-1/".into(),
            vm_id: None,
            owner: None,
            token_id: None,
            access_key: "bxc_abc".into(),
            secret_key: "sec_xyz".into(),
            writable: true,
            allow_protected_write: false,
            fallback_prefixes: vec!["demo/".into()],
            max_bytes: None,
            revoked_at: None,
            created_at: Utc::now(),
        };
        let rendered = render_guest_sccache_env("http://172.16.0.1:9002", "boxd-sccache", &ns);
        assert!(rendered.contains("unset SCCACHE_S3_NO_CREDENTIALS"));
        assert!(rendered.contains("SCCACHE_ENDPOINT='http://172.16.0.1:9002'"));
        assert!(rendered.contains("SCCACHE_BUCKET='boxd-sccache'"));
        assert!(rendered.contains("SCCACHE_S3_KEY_PREFIX='projects/demo/branches/feat-1/'"));
        assert!(rendered.contains("SCCACHE_S3_RW_MODE=READ_WRITE"));
        assert!(rendered.contains("AWS_ACCESS_KEY_ID='bxc_abc'"));
        assert!(rendered.contains("AWS_SECRET_ACCESS_KEY='sec_xyz'"));
        assert!(rendered.contains("AWS_REGION=us-east-1"));
    }

    struct TempSqliteDb {
        path: std::path::PathBuf,
    }

    impl TempSqliteDb {
        async fn connect() -> (Self, BoxdStore) {
            let path = std::env::temp_dir()
                .join(format!("boxd-cache-test-{}.sqlite", Uuid::new_v4()));
            let url = format!("sqlite://{}?mode=rwc", path.display());
            let store = BoxdStore::connect(&url).await.unwrap();
            (Self { path }, store)
        }
    }

    impl Drop for TempSqliteDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(format!("{}-wal", self.path.display()));
            let _ = std::fs::remove_file(format!("{}-shm", self.path.display()));
        }
    }

    fn make_test_cache_obj(
        bucket: &str,
        key: &str,
        size_bytes: u64,
        ts: DateTime<Utc>,
    ) -> CacheObjectRecord {
        CacheObjectRecord {
            object_key: key.to_string(),
            bucket: bucket.to_string(),
            namespace_id: None,
            project_id: Some("demo".to_string()),
            branch: Some("feat-1".to_string()),
            owner: None,
            token_id: None,
            size_bytes,
            protected: false,
            last_accessed_at: ts,
            created_at: ts,
        }
    }

    #[tokio::test]
    async fn concurrent_auto_lru_eviction_with_slow_delete_enforces_max_bytes() {
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let delete_started = Arc::new(Notify::new());
        let release_delete = Arc::new(Notify::new());
        let deleted_keys = Arc::new(Mutex::new(Vec::<String>::new()));

        let srv_started = Arc::clone(&delete_started);
        let srv_release = Arc::clone(&release_delete);
        let srv_deleted = Arc::clone(&deleted_keys);
        let srv_handle = tokio::spawn(async move {
            let mut req_idx = 0usize;
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let head = String::from_utf8_lossy(&buf);
                let first_line = head.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");

                if method == "DELETE" {
                    let current = req_idx;
                    req_idx += 1;
                    if current == 0 {
                        srv_started.notify_one();
                        srv_release.notified().await;
                    }
                    srv_deleted.lock().await.push(target.to_string());
                    let _ = stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await;
                } else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
                let _ = stream.flush().await;
            }
        });

        let (_db_guard, store) = TempSqliteDb::connect().await;
        let mut cfg = S3ProxyConfig::default();
        cfg.endpoint = format!("http://{addr}");
        cfg.access_key = Some("test-ak".to_string());
        cfg.secret_key = Some("test-sk".to_string());
        cfg.max_bytes = 300;
        cfg.target_ratio = 0.8; // target = 240
        let s3 = S3Client::from_config(&cfg).unwrap();

        let base_ts = Utc::now() - chrono::Duration::minutes(10);
        store
            .upsert_cache_object(&make_test_cache_obj(
                &cfg.bucket,
                "projects/demo/branches/feat-1/obj-1",
                200,
                base_ts,
            ))
            .await
            .unwrap();
        store
            .upsert_cache_object(&make_test_cache_obj(
                &cfg.bucket,
                "projects/demo/branches/feat-1/obj-2",
                200,
                base_ts + chrono::Duration::seconds(10),
            ))
            .await
            .unwrap();

        let store1 = store.clone();
        let s3_1 = s3.clone();
        let cfg1 = cfg.clone();
        let t1 = tokio::spawn(async move {
            try_auto_lru_eviction(&store1, &s3_1, &cfg1, None).await
        });

        // Wait until t1 is actively inside the slow S3 DELETE while holding eviction_mutex.
        delete_started.notified().await;

        // Simulate a concurrent PUT finishing its SQLite write while t1 is mid-eviction.
        store
            .upsert_cache_object(&make_test_cache_obj(
                &cfg.bucket,
                "projects/demo/branches/feat-1/obj-3",
                200,
                Utc::now(),
            ))
            .await
            .unwrap();

        let store2 = store.clone();
        let s3_2 = s3.clone();
        let cfg2 = cfg.clone();
        let t2 = tokio::spawn(async move {
            try_auto_lru_eviction(&store2, &s3_2, &cfg2, None).await
        });

        // Give t2 a moment to queue on eviction_mutex().lock().await, then release t1's DELETE.
        tokio::time::sleep(Duration::from_millis(20)).await;
        release_delete.notify_one();

        let r1 = t1.await.unwrap().unwrap();
        let r2 = t2.await.unwrap().unwrap();
        assert!(r1.is_some());
        assert!(r2.is_some());

        let stats = store.cache_stats().await.unwrap();
        assert!(
            stats.total_bytes <= cfg.max_bytes,
            "expected final total_bytes <= {}, got {}",
            cfg.max_bytes,
            stats.total_bytes
        );
        assert_eq!(stats.total_bytes, 200);
        assert!(
            store
                .get_cache_object("projects/demo/branches/feat-1/obj-1")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_cache_object("projects/demo/branches/feat-1/obj-2")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_cache_object("projects/demo/branches/feat-1/obj-3")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(deleted_keys.lock().await.len(), 2);

        srv_handle.abort();
    }

    #[tokio::test]
    async fn sync_s3_inventory_preserves_concurrent_post_scan_objects() {
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let list_started = Arc::new(Notify::new());
        let release_list = Arc::new(Notify::new());

        let srv_started = Arc::clone(&list_started);
        let srv_release = Arc::clone(&release_list);
        let srv_handle = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let Ok(n) = stream.read(&mut tmp).await else {
                    return;
                };
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }

            srv_started.notify_one();
            srv_release.notified().await;

            let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>boxd-sccache</Name>
  <IsTruncated>false</IsTruncated>
  <Contents>
    <Key>projects/demo/branches/feat-1/existing-obj</Key>
    <LastModified>2026-12-24T00:00:00.000Z</LastModified>
    <ETag>&quot;abc&quot;</ETag>
    <Size>100</Size>
  </Contents>
</ListBucketResult>"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                xml.len(),
                xml
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.flush().await;
        });

        let (_db_guard, store) = TempSqliteDb::connect().await;
        let mut cfg = S3ProxyConfig::default();
        cfg.endpoint = format!("http://{addr}");
        let s3 = S3Client::from_config(&cfg).unwrap();

        let old_ts = Utc::now() - chrono::Duration::seconds(60);
        store
            .upsert_cache_object(&make_test_cache_obj(
                &cfg.bucket,
                "projects/demo/branches/feat-1/stale-obj",
                150,
                old_ts,
            ))
            .await
            .unwrap();
        store
            .upsert_cache_object(&make_test_cache_obj(
                &cfg.bucket,
                "projects/demo/branches/feat-1/concurrent-touch-obj",
                120,
                old_ts,
            ))
            .await
            .unwrap();

        let store_sync = store.clone();
        let s3_sync = s3.clone();
        let cfg_sync = cfg.clone();
        let sync_task = tokio::spawn(async move {
            sync_s3_inventory(&store_sync, &s3_sync, &cfg_sync).await
        });

        // Wait until sync_s3_inventory has captured sync_started_at and is inside list_objects_v2.
        list_started.notified().await;

        // Concurrent PUT (created_at & last_accessed_at >= sync_started_at) and concurrent touch
        // arriving during the upstream S3 scan must not be pruned as stale.
        store
            .upsert_cache_object(&make_test_cache_obj(
                &cfg.bucket,
                "projects/demo/branches/feat-1/concurrent-put-obj",
                180,
                Utc::now(),
            ))
            .await
            .unwrap();
        store
            .touch_cache_object_access(
                "projects/demo/branches/feat-1/concurrent-touch-obj",
                Utc::now(),
            )
            .await
            .unwrap();

        release_list.notify_one();

        let sync_res = sync_task.await.unwrap().unwrap();
        assert_eq!(sync_res.scanned_objects, 1);
        assert_eq!(sync_res.removed_stale_objects, 1);
        assert!(
            store
                .get_cache_object("projects/demo/branches/feat-1/stale-obj")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_cache_object("projects/demo/branches/feat-1/existing-obj")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_cache_object("projects/demo/branches/feat-1/concurrent-put-obj")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_cache_object("projects/demo/branches/feat-1/concurrent-touch-obj")
                .await
                .unwrap()
                .is_some()
        );

        srv_handle.abort();
    }
}
