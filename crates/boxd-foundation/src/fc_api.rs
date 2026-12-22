//! Minimal Firecracker HTTP-over-Unix-Socket API client (`api.sock`) for Phase 2
//! same-VM pause/resume snapshotting (`PATCH /vm`, `POST /snapshot/create`, `PUT /snapshot/load`).
//! Uses zero extra crates beyond std `UnixStream` + `serde_json`.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct FirecrackerApiClient {
    pub api_sock: PathBuf,
    pub timeout: Duration,
}

impl FirecrackerApiClient {
    pub fn new(api_sock: impl AsRef<Path>) -> Self {
        Self {
            api_sock: api_sock.as_ref().to_path_buf(),
            timeout: Duration::from_secs(10),
        }
    }

    pub async fn request(&self, method: &'static str, path: &'static str, body: Option<Value>) -> Result<(u16, String)> {
        self.request_with_timeout(method, path, body, self.timeout).await
    }

    pub async fn request_with_timeout(
        &self,
        method: &'static str,
        path: &'static str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<(u16, String)> {
        let sock = self.api_sock.clone();
        let payload = body
            .map(|v| serde_json::to_vec(&v))
            .transpose()?
            .unwrap_or_default();

        tokio::task::spawn_blocking(move || -> Result<(u16, String)> {
            let mut stream = UnixStream::connect(&sock)
                .with_context(|| format!("failed to connect firecracker api sock {}", sock.display()))?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            let req = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(req.as_bytes())?;
            if !payload.is_empty() {
                stream.write_all(&payload)?;
            }
            stream.flush()?;

            let mut raw = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    bail!("unexpected EOF from firecracker api.sock before headers finished");
                }
                raw.extend_from_slice(&tmp[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
            };
            let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let code: u16 = head
                .lines()
                .next()
                .context("empty status line")?
                .split_whitespace()
                .nth(1)
                .context("missing status code")?
                .parse()
                .context("invalid status code")?;
            let content_len: usize = head
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        v.trim().parse().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            let mut body_bytes = raw[header_end + 4..].to_vec();
            while body_bytes.len() < content_len {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    break;
                }
                body_bytes.extend_from_slice(&tmp[..n]);
            }
            body_bytes.truncate(content_len);
            let resp_body = String::from_utf8_lossy(&body_bytes).into_owned();
            Ok((code, resp_body))
        })
        .await?
    }

    pub async fn pause(&self) -> Result<()> {
        let (code, body) = self
            .request("PATCH", "/vm", Some(json!({ "state": "Paused" })))
            .await?;
        if code >= 300 {
            bail!("firecracker pause failed ({code}): {body}");
        }
        Ok(())
    }

    pub async fn resume(&self) -> Result<()> {
        let (code, body) = self
            .request("PATCH", "/vm", Some(json!({ "state": "Resumed" })))
            .await?;
        if code >= 300 {
            bail!("firecracker resume failed ({code}): {body}");
        }
        Ok(())
    }

    /// Creates a **same-VM-only** full snapshot (`vmstate` + `mem.bin`).
    /// Per ADR-003, MUST NEVER be reused to clone multiple distinct VMs.
    pub async fn create_snapshot(&self, snapshot_path: &Path, mem_file_path: &Path) -> Result<()> {
        let (code, body) = self
            .request_with_timeout(
                "PUT",
                "/snapshot/create",
                Some(json!({
                    "snapshot_type": "Full",
                    "snapshot_path": snapshot_path,
                    "mem_file_path": mem_file_path
                })),
                Duration::from_secs(60),
            )
            .await?;
        if code >= 300 {
            bail!("firecracker snapshot/create failed ({code}): {body}");
        }
        Ok(())
    }

    /// Restores a **same-VM-only** full snapshot with `enable_diff_snapshots=false`
    /// and resumes execution immediately.
    pub async fn load_snapshot(&self, snapshot_path: &Path, mem_file_path: &Path) -> Result<()> {
        let (code, body) = self
            .request_with_timeout(
                "PUT",
                "/snapshot/load",
                Some(json!({
                    "snapshot_path": snapshot_path,
                    "mem_file_path": mem_file_path,
                    "enable_diff_snapshots": false,
                    "resume_vm": true
                })),
                Duration::from_secs(60),
            )
            .await?;
        if code >= 300 {
            bail!("firecracker snapshot/load failed ({code}): {body}");
        }
        Ok(())
    }
}
