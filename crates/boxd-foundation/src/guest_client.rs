//! Lightweight HTTP/1.1 client over Firecracker hybrid `AF_VSOCK` sockets
//! plus the `fsfreeze` / `fsthaw` safety contract modeled after `e2b-dev/runtime`.

use std::io::{Read, Write};
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::vsock::{DEFAULT_GUEST_PORT, connect_vsock};

const FSTHAW_MAX_ATTEMPTS: usize = 3;
const FSTHAW_BACKOFF_MS: u64 = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuestExecRequest {
    pub cmd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub detach: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuestExecResponse {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    #[serde(default)]
    pub exec_id: Option<String>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub detached_pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuestSecretRequest {
    pub name: String,
    pub value: String,
}

/// Client talking to `boxd-guest` over a Firecracker vsock Unix socket.
#[derive(Debug, Clone)]
pub struct GuestVsockClient {
    pub vsock_uds_path: std::path::PathBuf,
    pub guest_port: NonZeroU32,
    pub connect_timeout: Duration,
}

impl GuestVsockClient {
    pub fn new(vsock_uds_path: impl AsRef<Path>) -> Self {
        Self {
            vsock_uds_path: vsock_uds_path.as_ref().to_path_buf(),
            guest_port: NonZeroU32::new(DEFAULT_GUEST_PORT).expect("non-zero default port"),
            connect_timeout: Duration::from_secs(5),
        }
    }

    pub async fn request_json(
        &self,
        method: &'static str,
        path: &'static str,
        body: Option<Value>,
    ) -> Result<(u16, Value)> {
        let sock = self.vsock_uds_path.clone();
        let port = self.guest_port;
        let timeout = self.connect_timeout;
        let payload = body
            .map(|v| serde_json::to_vec(&v))
            .transpose()?
            .unwrap_or_default();

        tokio::task::spawn_blocking(move || -> Result<(u16, Value)> {
            let mut stream = connect_vsock(&sock, port, timeout)
                .with_context(|| format!("failed to dial vsock {}", sock.display()))?;
            let req = format!(
                "{method} {path} HTTP/1.1\r\nHost: boxd-guest\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(req.as_bytes())?;
            if !payload.is_empty() {
                stream.write_all(&payload)?;
            }
            stream.flush()?;

            let mut buf = Vec::new();
            stream.read_to_end(&mut buf)?;
            parse_http_json_response(&buf)
        })
        .await?
    }

    pub async fn health(&self) -> Result<Value> {
        let (code, body) = self.request_json("GET", "/health", None).await?;
        if code >= 400 {
            bail!("guest /health returned HTTP {code}: {body}");
        }
        Ok(body)
    }

    pub async fn exec(&self, req: &GuestExecRequest) -> Result<GuestExecResponse> {
        let (code, body) = self
            .request_json("POST", "/exec", Some(serde_json::to_value(req)?))
            .await?;
        if code >= 400 {
            bail!("guest /exec returned HTTP {code}: {body}");
        }
        Ok(serde_json::from_value(body)?)
    }

    pub async fn cancel_exec(&self, exec_id: &str) -> Result<bool> {
        let (code, body) = self
            .request_json(
                "POST",
                "/exec/cancel",
                Some(serde_json::json!({ "exec_id": exec_id })),
            )
            .await?;
        if code == 404 {
            return Ok(false);
        }
        if code >= 400 {
            bail!("guest /exec/cancel returned HTTP {code}: {body}");
        }
        Ok(body.get("cancelled").and_then(|v| v.as_bool()).unwrap_or(false))
    }

    pub async fn inject_secret(&self, name: &str, value: &str) -> Result<()> {
        let (code, body) = self
            .request_json(
                "POST",
                "/secrets",
                Some(serde_json::to_value(GuestSecretRequest {
                    name: name.to_string(),
                    value: value.to_string(),
                })?),
            )
            .await?;
        if code >= 400 {
            bail!("guest /secrets returned HTTP {code}: {body}");
        }
        Ok(())
    }

    pub async fn fsfreeze(&self) -> Result<()> {
        let (code, body) = self.request_json("POST", "/fsfreeze", None).await?;
        if code >= 400 {
            bail!("guest /fsfreeze returned HTTP {code}: {body}");
        }
        Ok(())
    }

    pub async fn fsthaw(&self) -> Result<()> {
        let (code, body) = self.request_json("POST", "/fsthaw", None).await?;
        if code >= 400 {
            bail!("guest /fsthaw returned HTTP {code}: {body}");
        }
        Ok(())
    }

    /// Runs `op` while the guest `/data` filesystem is frozen.
    /// Per `e2b-dev/runtime` (`fsfreeze_pause_test.go`), even if `fsfreeze()`
    /// fails or times out, `fsthaw()` is retried to avoid leaving the guest deadlocked.
    pub async fn with_fsfreeze<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        if let Err(freeze_err) = self.fsfreeze().await {
            let _ = self.thaw_with_retry().await;
            return Err(freeze_err).context("fsfreeze failed (best-effort fsthaw attempted)");
        }
        let op_res = op().await;
        let thaw_res = self.thaw_with_retry().await;
        match (op_res, thaw_res) {
            (Ok(val), Ok(())) => Ok(val),
            (Err(e), Ok(())) => Err(e),
            (Ok(_), Err(te)) => Err(te).context("snapshot op succeeded but fsthaw failed"),
            (Err(e), Err(te)) => Err(e).context(format!("op failed and fsthaw also failed: {te}")),
        }
    }

    pub async fn thaw_with_retry(&self) -> Result<()> {
        let mut last_err = None;
        for attempt in 1..=FSTHAW_MAX_ATTEMPTS {
            match self.fsthaw().await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < FSTHAW_MAX_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(
                            FSTHAW_BACKOFF_MS * (attempt as u64),
                        ))
                        .await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("fsthaw failed")))
    }
}

pub fn parse_http_json_response(bytes: &[u8]) -> Result<(u16, Value)> {
    let text = std::str::from_utf8(bytes).context("non-utf8 response from guest")?;
    let (head, body) = text
        .split_once("\r\n\r\n")
        .context("malformed HTTP response (missing header/body separator)")?;
    let status_line = head.lines().next().context("empty HTTP status line")?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .context("missing HTTP status code")?
        .parse()
        .context("invalid HTTP status code")?;
    let json = if body.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(body).with_context(|| format!("invalid JSON body: {body}"))?
    };
    Ok((code, json))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_guest_http_json_response() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"ok\"}";
        let (code, body) = parse_http_json_response(raw).unwrap();
        assert_eq!(code, 200);
        assert_eq!(body["status"], "ok");
    }
}
