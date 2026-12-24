//! Host-side S3-compatible `sccache` Namespace & LRU Gateway (`boxd-sccache-proxy`, #9).
//!
//! Enforces per-project/branch writable prefix isolation, protects shared/main prefixes
//! from cache poisoning, provides read-through fallback to shared RO prefixes, tracks
//! object access timestamps in SQLite, and triggers automatic LRU eviction when thresholds
//! are exceeded.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, OriginalUri, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, head},
    Router,
};
use boxd_api::cache_routes::{
    CacheProxyMetrics, S3Backend, S3Client, S3ListObjectsResult, S3ProxyConfig,
    try_auto_lru_eviction,
};
use boxd_domain::project::{CacheNamespaceRecord, CacheObjectRecord};
use boxd_foundation::sccache::{
    is_protected_prefix, parse_sigv4_authorization, validate_namespace_write, verify_sigv4_request,
};
use boxd_store::BoxdStore;
use chrono::Utc;
use serde_json::json;

const MAX_S3_OBJECT_BODY_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone)]
pub struct SccacheProxyState {
    pub store: BoxdStore,
    pub s3: S3Client,
    pub config: S3ProxyConfig,
    pub metrics: Arc<CacheProxyMetrics>,
}

pub fn build_sccache_proxy_router(state: SccacheProxyState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/:bucket", head(head_bucket_handler).get(list_objects_handler))
        .route(
            "/:bucket/*key",
            head(head_object_handler)
                .get(get_object_handler)
                .put(put_object_handler)
                .delete(delete_object_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_S3_OBJECT_BODY_BYTES))
        .with_state(state)
}

async fn health_handler(State(state): State<SccacheProxyState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        axum::Json(json!({
            "status": "ok",
            "service": "boxd-sccache-proxy",
            "bucket": state.config.bucket,
            "metrics": state.metrics.snapshot(),
        })),
    )
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn s3_error(status: StatusCode, code: &str, message: &str, resource: &str) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <Error><Code>{}</Code><Message>{}</Message><Resource>{}</Resource></Error>",
        xml_escape(code),
        xml_escape(message),
        xml_escape(resource)
    );
    (
        status,
        [(header::CONTENT_TYPE, "application/xml")],
        body,
    )
        .into_response()
}

fn validate_bucket(state: &SccacheProxyState, bucket: &str, resource: &str) -> Result<(), Response> {
    if bucket != state.config.bucket {
        return Err(s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchBucket",
            "The specified bucket does not exist",
            resource,
        ));
    }
    Ok(())
}

fn collect_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(headers.len());
    for (k, v) in headers {
        if let Ok(vs) = v.to_str() {
            out.push((k.as_str().to_ascii_lowercase(), vs.to_string()));
        }
    }
    out
}

async fn authenticate_sigv4(
    state: &SccacheProxyState,
    method: &str,
    uri: &OriginalUri,
    headers: &HeaderMap,
    payload: Option<&[u8]>,
) -> Result<Option<CacheNamespaceRecord>, Response> {
    let Some(auth_val) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Ok(None);
    };

    let resource = uri.0.path();
    let parsed = match parse_sigv4_authorization(auth_val) {
        Ok(p) => p,
        Err(_) => {
            state.metrics.denied.fetch_add(1, Ordering::Relaxed);
            return Err(s3_error(
                StatusCode::FORBIDDEN,
                "AccessDenied",
                "Invalid AWS SigV4 Authorization header",
                resource,
            ));
        }
    };

    let grant = match state
        .store
        .find_active_cache_namespace_by_access_key(&parsed.access_key)
        .await
    {
        Ok(Some(g)) => g,
        Ok(None) => {
            state.metrics.denied.fetch_add(1, Ordering::Relaxed);
            return Err(s3_error(
                StatusCode::FORBIDDEN,
                "InvalidAccessKeyId",
                "Unknown or revoked cache access key",
                resource,
            ));
        }
        Err(e) => {
            return Err(s3_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalError",
                &e.to_string(),
                resource,
            ));
        }
    };

    let hdr_vec = collect_headers(headers);
    let raw_query = uri.0.query().unwrap_or("");
    if let Err(_e) = verify_sigv4_request(
        method,
        uri.0.path(),
        raw_query,
        &hdr_vec,
        payload,
        &grant.secret_key,
    ) {
        state.metrics.denied.fetch_add(1, Ordering::Relaxed);
        return Err(s3_error(
            StatusCode::FORBIDDEN,
            "SignatureDoesNotMatch",
            "The request signature we calculated does not match the signature you provided",
            resource,
        ));
    }

    Ok(Some(grant))
}

fn normalize_prefix_str(p: &str) -> String {
    let trimmed = p.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.ends_with('/') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/")
    }
}

fn is_key_readable(
    grant: Option<&CacheNamespaceRecord>,
    key: &str,
    protected_prefixes: &[String],
) -> bool {
    let k = key.trim_start_matches('/');
    if k.is_empty() || k.contains("..") || k.contains('\\') || k.contains('\0') {
        return false;
    }
    if is_protected_prefix(k, protected_prefixes) {
        return true;
    }
    if let Some(g) = grant {
        let gp = normalize_prefix_str(&g.prefix);
        if !gp.is_empty() && k.starts_with(&gp) {
            return true;
        }
        for fb in &g.fallback_prefixes {
            let fbn = normalize_prefix_str(fb);
            if !fbn.is_empty() && k.starts_with(&fbn) {
                return true;
            }
        }
    }
    false
}

fn is_list_prefix_allowed(
    grant: Option<&CacheNamespaceRecord>,
    prefix: &str,
    protected_prefixes: &[String],
) -> bool {
    let p = prefix.trim_start_matches('/');
    if p.is_empty() {
        return true;
    }
    if is_key_readable(grant, p, protected_prefixes) {
        return true;
    }
    let norm_p = normalize_prefix_str(p);
    if protected_prefixes.iter().any(|pp| pp.starts_with(&norm_p)) {
        return true;
    }
    if let Some(g) = grant {
        if g.prefix.starts_with(&norm_p) {
            return true;
        }
        if g.fallback_prefixes
            .iter()
            .any(|fb| normalize_prefix_str(fb).starts_with(&norm_p))
        {
            return true;
        }
    }
    false
}

async fn head_bucket_handler(
    State(state): State<SccacheProxyState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Path(bucket): Path<String>,
) -> Response {
    let orig = OriginalUri(uri.clone());
    if let Err(resp) = authenticate_sigv4(&state, "HEAD", &orig, &headers, Some(b"")).await {
        return resp;
    }
    if let Err(resp) = validate_bucket(&state, &bucket, uri.path()) {
        return resp;
    }
    match state.s3.head_bucket(&bucket).await {
        Ok(true) => StatusCode::OK.into_response(),
        Ok(false) => s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchBucket",
            "The specified bucket does not exist",
            uri.path(),
        ),
        Err(e) => s3_error(
            StatusCode::BAD_GATEWAY,
            "UpstreamError",
            &e.to_string(),
            uri.path(),
        ),
    }
}

async fn list_objects_handler(
    State(state): State<SccacheProxyState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Path(bucket): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let orig = OriginalUri(uri.clone());
    let grant = match authenticate_sigv4(&state, "GET", &orig, &headers, Some(b"")).await {
        Ok(g) => g,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_bucket(&state, &bucket, uri.path()) {
        return resp;
    }
    let prefix = params
        .get("prefix")
        .filter(|s| !s.is_empty())
        .cloned();
    let continuation_token = params
        .get("continuation-token")
        .filter(|s| !s.is_empty())
        .cloned();
    let max_keys = match params.get("max-keys").map(String::as_str) {
        Some(raw) if !raw.trim().is_empty() => match raw.trim().parse::<u32>() {
            Ok(n) => Some(n),
            Err(_) => {
                return s3_error(
                    StatusCode::BAD_REQUEST,
                    "InvalidArgument",
                    "Invalid max-keys parameter",
                    uri.path(),
                );
            }
        },
        _ => None,
    };
    if let Some(ref p) = prefix {
        if !is_list_prefix_allowed(grant.as_ref(), p, &state.config.protected_prefixes) {
            state.metrics.denied.fetch_add(1, Ordering::Relaxed);
            return s3_error(
                StatusCode::FORBIDDEN,
                "AccessDenied",
                "Access denied for cache list prefix",
                uri.path(),
            );
        }
    }

    let mut res = match state
        .s3
        .list_objects_v2(
            &bucket,
            prefix.as_deref(),
            continuation_token.as_deref(),
            max_keys,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return s3_error(
                StatusCode::BAD_GATEWAY,
                "UpstreamError",
                &e.to_string(),
                uri.path(),
            );
        }
    };

    res.objects
        .retain(|o| is_key_readable(grant.as_ref(), &o.key, &state.config.protected_prefixes));

    let xml = render_list_objects_v2_xml(&bucket, prefix.as_deref().unwrap_or(""), &res);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml")],
        xml,
    )
        .into_response()
}

fn render_list_objects_v2_xml(
    bucket: &str,
    prefix: &str,
    res: &S3ListObjectsResult,
) -> String {
    let mut xml = String::with_capacity(512 + res.objects.len() * 160);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">");
    xml.push_str(&format!("<Name>{}</Name>", xml_escape(bucket)));
    xml.push_str(&format!("<Prefix>{}</Prefix>", xml_escape(prefix)));
    xml.push_str(&format!("<KeyCount>{}</KeyCount>", res.objects.len()));
    xml.push_str(&format!(
        "<IsTruncated>{}</IsTruncated>",
        if res.is_truncated { "true" } else { "false" }
    ));
    if let Some(ref tok) = res.next_continuation_token {
        xml.push_str(&format!(
            "<NextContinuationToken>{}</NextContinuationToken>",
            xml_escape(tok)
        ));
    }
    for obj in &res.objects {
        xml.push_str("<Contents>");
        xml.push_str(&format!("<Key>{}</Key>", xml_escape(&obj.key)));
        if let Some(ref lm) = obj.last_modified {
            xml.push_str(&format!("<LastModified>{}</LastModified>", xml_escape(lm)));
        }
        if let Some(ref et) = obj.etag {
            xml.push_str(&format!("<ETag>{}</ETag>", xml_escape(et)));
        }
        xml.push_str(&format!("<Size>{}</Size>", obj.size_bytes));
        xml.push_str("</Contents>");
    }
    for cp in &res.common_prefixes {
        xml.push_str(&format!(
            "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
            xml_escape(cp)
        ));
    }
    xml.push_str("</ListBucketResult>");
    xml
}

fn build_object_response(
    status: StatusCode,
    content_length: u64,
    content_type: Option<&str>,
    etag: Option<&str>,
    last_modified: Option<&str>,
    body: Vec<u8>,
) -> Response {
    let mut resp = Response::new(axum::body::Body::from(body));
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&content_length.to_string()) {
        headers.insert(header::CONTENT_LENGTH, v);
    }
    let ct = content_type.unwrap_or("application/octet-stream");
    if let Ok(v) = HeaderValue::from_str(ct) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    if let Some(et) = etag {
        if let Ok(v) = HeaderValue::from_str(et) {
            headers.insert(header::ETAG, v);
        }
    }
    if let Some(lm) = last_modified {
        if let Ok(v) = HeaderValue::from_str(lm) {
            headers.insert(header::LAST_MODIFIED, v);
        }
    }
    resp
}

async fn head_object_handler(
    State(state): State<SccacheProxyState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Path((bucket, raw_key)): Path<(String, String)>,
) -> Response {
    let orig = OriginalUri(uri.clone());
    let grant = match authenticate_sigv4(&state, "HEAD", &orig, &headers, Some(b"")).await {
        Ok(g) => g,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_bucket(&state, &bucket, uri.path()) {
        return resp;
    }
    let key = raw_key.trim_start_matches('/').to_string();
    if !is_key_readable(grant.as_ref(), &key, &state.config.protected_prefixes) {
        state.metrics.denied.fetch_add(1, Ordering::Relaxed);
        return s3_error(
            StatusCode::FORBIDDEN,
            "AccessDenied",
            "Access denied for cache key",
            uri.path(),
        );
    }

    match state.s3.head_object(&bucket, &key).await {
        Ok(Some(meta)) => {
            state.metrics.hits.fetch_add(1, Ordering::Relaxed);
            let _ = state.store.touch_cache_object_access(&key, Utc::now()).await;
            return build_object_response(
                StatusCode::OK,
                meta.content_length,
                meta.content_type.as_deref(),
                meta.etag.as_deref(),
                meta.last_modified.as_deref(),
                Vec::new(),
            );
        }
        Ok(None) => {}
        Err(e) => {
            return s3_error(
                StatusCode::BAD_GATEWAY,
                "UpstreamError",
                &e.to_string(),
                uri.path(),
            );
        }
    }

    if let Some(ref g) = grant {
        let gp = normalize_prefix_str(&g.prefix);
        if key.starts_with(&gp) {
            let rel = &key[gp.len()..];
            if !rel.is_empty() {
                for fb in &g.fallback_prefixes {
                    let fb_key = format!("{}{}", normalize_prefix_str(fb), rel);
                    if let Ok(Some(meta)) = state.s3.head_object(&bucket, &fb_key).await {
                        state.metrics.hits.fetch_add(1, Ordering::Relaxed);
                        state.metrics.fallback_hits.fetch_add(1, Ordering::Relaxed);
                        let _ = state
                            .store
                            .touch_cache_object_access(&fb_key, Utc::now())
                            .await;
                        return build_object_response(
                            StatusCode::OK,
                            meta.content_length,
                            meta.content_type.as_deref(),
                            meta.etag.as_deref(),
                            meta.last_modified.as_deref(),
                            Vec::new(),
                        );
                    }
                }
            }
        }
    }

    state.metrics.misses.fetch_add(1, Ordering::Relaxed);
    s3_error(
        StatusCode::NOT_FOUND,
        "NoSuchKey",
        "The specified key does not exist",
        uri.path(),
    )
}

async fn get_object_handler(
    State(state): State<SccacheProxyState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Path((bucket, raw_key)): Path<(String, String)>,
) -> Response {
    let orig = OriginalUri(uri.clone());
    let grant = match authenticate_sigv4(&state, "GET", &orig, &headers, Some(b"")).await {
        Ok(g) => g,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_bucket(&state, &bucket, uri.path()) {
        return resp;
    }
    let key = raw_key.trim_start_matches('/').to_string();
    if !is_key_readable(grant.as_ref(), &key, &state.config.protected_prefixes) {
        state.metrics.denied.fetch_add(1, Ordering::Relaxed);
        return s3_error(
            StatusCode::FORBIDDEN,
            "AccessDenied",
            "Access denied for cache key",
            uri.path(),
        );
    }

    match state.s3.get_object(&bucket, &key).await {
        Ok(Some(obj)) => {
            state.metrics.hits.fetch_add(1, Ordering::Relaxed);
            let _ = state.store.touch_cache_object_access(&key, Utc::now()).await;
            return build_object_response(
                StatusCode::OK,
                obj.body.len() as u64,
                obj.content_type.as_deref(),
                obj.etag.as_deref(),
                obj.last_modified.as_deref(),
                obj.body,
            );
        }
        Ok(None) => {}
        Err(e) => {
            return s3_error(
                StatusCode::BAD_GATEWAY,
                "UpstreamError",
                &e.to_string(),
                uri.path(),
            );
        }
    }

    if let Some(ref g) = grant {
        let gp = normalize_prefix_str(&g.prefix);
        if key.starts_with(&gp) {
            let rel = &key[gp.len()..];
            if !rel.is_empty() {
                for fb in &g.fallback_prefixes {
                    let fb_key = format!("{}{}", normalize_prefix_str(fb), rel);
                    if let Ok(Some(obj)) = state.s3.get_object(&bucket, &fb_key).await {
                        state.metrics.hits.fetch_add(1, Ordering::Relaxed);
                        state.metrics.fallback_hits.fetch_add(1, Ordering::Relaxed);
                        let _ = state
                            .store
                            .touch_cache_object_access(&fb_key, Utc::now())
                            .await;
                        return build_object_response(
                            StatusCode::OK,
                            obj.body.len() as u64,
                            obj.content_type.as_deref(),
                            obj.etag.as_deref(),
                            obj.last_modified.as_deref(),
                            obj.body,
                        );
                    }
                }
            }
        }
    }

    state.metrics.misses.fetch_add(1, Ordering::Relaxed);
    s3_error(
        StatusCode::NOT_FOUND,
        "NoSuchKey",
        "The specified key does not exist",
        uri.path(),
    )
}

async fn put_object_handler(
    State(state): State<SccacheProxyState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Path((bucket, raw_key)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let orig = OriginalUri(uri.clone());
    let grant = match authenticate_sigv4(&state, "PUT", &orig, &headers, Some(&body)).await {
        Ok(Some(g)) => g,
        Ok(None) => {
            state.metrics.denied.fetch_add(1, Ordering::Relaxed);
            return s3_error(
                StatusCode::FORBIDDEN,
                "AccessDenied",
                "Write operations require authenticated writable cache namespace credentials",
                uri.path(),
            );
        }
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_bucket(&state, &bucket, uri.path()) {
        return resp;
    }
    let key = raw_key.trim_start_matches('/').to_string();
    if let Err(reason) = validate_namespace_write(
        &grant.prefix,
        grant.writable,
        grant.allow_protected_write,
        &key,
        &state.config.protected_prefixes,
    ) {
        state.metrics.denied.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            namespace_id = %grant.id,
            grant_prefix = %grant.prefix,
            key = %key,
            reason = reason.as_str(),
            "blocked sccache PUT request"
        );
        return s3_error(
            StatusCode::FORBIDDEN,
            "AccessDenied",
            &format!("Cache write denied: {}", reason.as_str()),
            uri.path(),
        );
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let etag = match state
        .s3
        .put_object(&bucket, &key, body.to_vec(), content_type)
        .await
    {
        Ok(et) => et,
        Err(e) => {
            return s3_error(
                StatusCode::BAD_GATEWAY,
                "UpstreamError",
                &e.to_string(),
                uri.path(),
            );
        }
    };

    state.metrics.puts.fetch_add(1, Ordering::Relaxed);
    let now = Utc::now();
    let rec = CacheObjectRecord {
        object_key: key.clone(),
        bucket: bucket.clone(),
        namespace_id: Some(grant.id.clone()),
        project_id: Some(grant.project_id.clone()),
        branch: Some(grant.branch.clone()),
        owner: grant.owner.clone(),
        token_id: grant.token_id.clone(),
        size_bytes: body.len() as u64,
        protected: is_protected_prefix(&key, &state.config.protected_prefixes),
        last_accessed_at: now,
        created_at: now,
    };
    if let Err(e) = state.store.upsert_cache_object(&rec).await {
        tracing::warn!(key = %key, error = %e, "failed to record cache object metadata");
    }

    match try_auto_lru_eviction(&state.store, &state.s3, &state.config, Some(&grant.id)).await {
        Ok(Some(ev)) if ev.evicted_count > 0 => {
            state
                .metrics
                .evictions
                .fetch_add(ev.evicted_count, Ordering::Relaxed);
            tracing::info!(
                evicted_count = ev.evicted_count,
                evicted_bytes = ev.evicted_bytes,
                after_bytes = ev.after_bytes,
                "automatic sccache LRU eviction completed"
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "automatic sccache LRU eviction failed"),
    }

    let mut resp = StatusCode::OK.into_response();
    if let Some(et) = etag {
        if let Ok(v) = HeaderValue::from_str(&et) {
            resp.headers_mut().insert(header::ETAG, v);
        }
    }
    resp
}

async fn delete_object_handler(
    State(state): State<SccacheProxyState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Path((_bucket, _raw_key)): Path<(String, String)>,
) -> Response {
    let orig = OriginalUri(uri.clone());
    let _ = authenticate_sigv4(&state, "DELETE", &orig, &headers, Some(b"")).await;
    state.metrics.denied.fetch_add(1, Ordering::Relaxed);
    s3_error(
        StatusCode::FORBIDDEN,
        "AccessDenied",
        "Guest DELETE is prohibited; objects are reclaimed only by host LRU eviction",
        uri.path(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxd_foundation::sccache::sign_sigv4_headers;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn spawn_proxy_for_test(
        max_bytes: u64,
        target_ratio: f64,
    ) -> (String, BoxdStore, S3Client, Arc<CacheProxyMetrics>) {
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();
        let s3 = S3Client::memory();
        let metrics = Arc::new(CacheProxyMetrics::default());
        let mut config = S3ProxyConfig::default();
        config.max_bytes = max_bytes;
        config.target_ratio = target_ratio;

        let app = build_sccache_proxy_router(SccacheProxyState {
            store: store.clone(),
            s3: s3.clone(),
            config,
            metrics: metrics.clone(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr.to_string(), store, s3, metrics)
    }

    async fn send_s3(
        host_port: &str,
        method: &str,
        path: &str,
        query: &str,
        creds: Option<(&str, &str, bool)>,
        body: &[u8],
    ) -> (u16, Vec<u8>) {
        let mut headers = vec![
            ("Host".to_string(), host_port.to_string()),
            ("Connection".to_string(), "close".to_string()),
            ("Content-Length".to_string(), body.len().to_string()),
        ];
        if let Some((ak, sk, unsigned_payload)) = creds {
            let signed = sign_sigv4_headers(
                method,
                path,
                query,
                host_port,
                &[],
                body,
                unsigned_payload,
                ak,
                sk,
                "us-east-1",
                "s3",
                "20261224T080000Z",
            )
            .unwrap();
            headers.extend(signed);
        }
        let target = if query.is_empty() {
            path.to_string()
        } else {
            format!("{path}?{query}")
        };
        let mut req = format!("{method} {target} HTTP/1.1\r\n");
        for (k, v) in &headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");

        let mut stream = TcpStream::connect(host_port).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        if !body.is_empty() {
            stream.write_all(body).await.unwrap();
        }
        stream.flush().await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let hdr_end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&raw[..hdr_end]).unwrap();
        let code: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (code, raw[hdr_end + 4..].to_vec())
    }

    #[tokio::test]
    async fn proxy_enforces_prefix_isolation_ro_protection_fallback_and_lru() {
        let (addr, store, s3, _metrics) = spawn_proxy_for_test(400, 0.5).await;

        // Seed protected object directly in upstream S3
        s3.put_object(
            "boxd-sccache",
            "medivhc-nexus-next/obj/shared",
            b"shared-artifact".to_vec(),
            None,
        )
        .await
        .unwrap();
        store
            .upsert_cache_object(&CacheObjectRecord {
                object_key: "medivhc-nexus-next/obj/shared".into(),
                bucket: "boxd-sccache".into(),
                namespace_id: None,
                project_id: Some("medivhc-nexus-next".into()),
                branch: Some("main".into()),
                owner: None,
                token_id: None,
                size_bytes: 15,
                protected: true,
                last_accessed_at: Utc::now() - chrono::Duration::hours(2),
                created_at: Utc::now() - chrono::Duration::hours(2),
            })
            .await
            .unwrap();

        // Provision branch A and branch B grants
        let now = Utc::now();
        let ns_a = CacheNamespaceRecord {
            id: "ns-a".into(),
            project_id: "medivhc-nexus-next".into(),
            branch: "feat/a".into(),
            prefix: "projects/medivhc-nexus-next/branches/feat-a/".into(),
            vm_id: Some("vm-a".into()),
            owner: Some("alice".into()),
            token_id: None,
            access_key: "bxc_key_a".into(),
            secret_key: "sec_key_a".into(),
            writable: true,
            allow_protected_write: false,
            fallback_prefixes: vec!["medivhc-nexus-next/".into()],
            max_bytes: None,
            revoked_at: None,
            created_at: now,
        };
        let ns_b = CacheNamespaceRecord {
            id: "ns-b".into(),
            project_id: "medivhc-nexus-next".into(),
            branch: "feat/b".into(),
            prefix: "projects/medivhc-nexus-next/branches/feat-b/".into(),
            vm_id: Some("vm-b".into()),
            owner: Some("bob".into()),
            token_id: None,
            access_key: "bxc_key_b".into(),
            secret_key: "sec_key_b".into(),
            writable: true,
            allow_protected_write: false,
            fallback_prefixes: vec!["medivhc-nexus-next/".into()],
            max_bytes: None,
            revoked_at: None,
            created_at: now,
        };
        store.insert_cache_namespace(&ns_a).await.unwrap();
        store.insert_cache_namespace(&ns_b).await.unwrap();

        // 1. Anonymous RO: PUT blocked (403), GET protected allowed (200), GET private blocked (403)
        let (code, body) = send_s3(
            &addr,
            "PUT",
            "/boxd-sccache/medivhc-nexus-next/poison",
            "",
            None,
            b"bad",
        )
        .await;
        assert_eq!(code, 403);
        assert!(String::from_utf8_lossy(&body).contains("AccessDenied"));

        let (code, body) = send_s3(
            &addr,
            "GET",
            "/boxd-sccache/medivhc-nexus-next/obj/shared",
            "",
            None,
            b"",
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(body, b"shared-artifact");

        // 2. Branch A PUT (UNSIGNED-PAYLOAD) & GET own prefix works
        let (code, _) = send_s3(
            &addr,
            "PUT",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/feat-a/.sccache_check",
            "",
            Some(("bxc_key_a", "sec_key_a", true)),
            b"ok",
        )
        .await;
        assert_eq!(code, 200);

        let (code, _) = send_s3(
            &addr,
            "PUT",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/feat-a/obj1",
            "",
            Some(("bxc_key_a", "sec_key_a", false)),
            &vec![b'a'; 150],
        )
        .await;
        assert_eq!(code, 200);

        let (code, body) = send_s3(
            &addr,
            "GET",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/feat-a/obj1",
            "",
            Some(("bxc_key_a", "sec_key_a", false)),
            b"",
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(body.len(), 150);

        // 3. Branch A cannot write to Branch B, protected prefixes, main, master, nor DELETE
        for forbidden_put in [
            "/boxd-sccache/projects/medivhc-nexus-next/branches/feat-b/evil",
            "/boxd-sccache/medivhc-nexus-next/poison",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/main/poison",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/master/poison",
            "/boxd-sccache/protected/poison",
            "/boxd-sccache/warmup/poison",
        ] {
            let (code, _) = send_s3(
                &addr,
                "PUT",
                forbidden_put,
                "",
                Some(("bxc_key_a", "sec_key_a", false)),
                b"evil",
            )
            .await;
            assert_eq!(code, 403, "expected 403 for PUT {forbidden_put}");
        }

        // Authenticated READ_ONLY grant (`writable: false`) cannot PUT even to its own prefix
        let ns_ro = CacheNamespaceRecord {
            id: "ns-ro".into(),
            project_id: "medivhc-nexus-next".into(),
            branch: "ro-view".into(),
            prefix: "projects/medivhc-nexus-next/branches/ro-view/".into(),
            vm_id: None,
            owner: Some("carol".into()),
            token_id: None,
            access_key: "bxc_key_ro".into(),
            secret_key: "sec_key_ro".into(),
            writable: false,
            allow_protected_write: false,
            fallback_prefixes: vec!["medivhc-nexus-next/".into()],
            max_bytes: None,
            revoked_at: None,
            created_at: now,
        };
        store.insert_cache_namespace(&ns_ro).await.unwrap();
        let (code, _) = send_s3(
            &addr,
            "PUT",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/ro-view/obj",
            "",
            Some(("bxc_key_ro", "sec_key_ro", false)),
            b"ro-deny",
        )
        .await;
        assert_eq!(code, 403);
        let (code, body) = send_s3(
            &addr,
            "GET",
            "/boxd-sccache/medivhc-nexus-next/obj/shared",
            "",
            Some(("bxc_key_ro", "sec_key_ro", false)),
            b"",
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(body, b"shared-artifact");

        let (code, _) = send_s3(
            &addr,
            "DELETE",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/feat-a/obj1",
            "",
            Some(("bxc_key_a", "sec_key_a", false)),
            b"",
        )
        .await;
        assert_eq!(code, 403);

        // 4. Branch A cannot read Branch B private object; anonymous cannot read Branch A private object
        let (code, _) = send_s3(
            &addr,
            "GET",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/feat-a/obj1",
            "",
            None,
            b"",
        )
        .await;
        assert_eq!(code, 403);

        let (code, _) = send_s3(
            &addr,
            "GET",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/feat-b/secret",
            "",
            Some(("bxc_key_a", "sec_key_a", false)),
            b"",
        )
        .await;
        assert_eq!(code, 403);

        // 5. Read-through fallback: GET on feat-a/obj/shared hits medivhc-nexus-next/obj/shared
        // without copying into feat-a or mutating protected prefix
        let (code, body) = send_s3(
            &addr,
            "GET",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/feat-a/obj/shared",
            "",
            Some(("bxc_key_a", "sec_key_a", false)),
            b"",
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(body, b"shared-artifact");
        assert!(
            s3.head_object("boxd-sccache", "projects/medivhc-nexus-next/branches/feat-a/obj/shared")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            s3.get_object("boxd-sccache", "medivhc-nexus-next/obj/shared")
                .await
                .unwrap()
                .unwrap()
                .body,
            b"shared-artifact"
        );

        // 6. Auto LRU eviction on PUT when total > 400 bytes (target = 200 bytes)
        let (code, _) = send_s3(
            &addr,
            "PUT",
            "/boxd-sccache/projects/medivhc-nexus-next/branches/feat-b/obj2",
            "",
            Some(("bxc_key_b", "sec_key_b", false)),
            &vec![b'b'; 260],
        )
        .await;
        assert_eq!(code, 200);

        // Protected object MUST remain; oldest evictable object (feat-a/obj1) should be evicted!
        assert!(
            s3.head_object("boxd-sccache", "medivhc-nexus-next/obj/shared")
                .await
                .unwrap()
                .is_some()
        );
        let stats = store.cache_stats().await.unwrap();
        assert!(stats.total_bytes <= 400, "expected <= 400, got {}", stats.total_bytes);
    }
}
