//! Lightweight guest agent running inside L2 Firecracker MicroVMs.
//! Serves `/health`, `/exec`, `/exec/cancel`, `/fsfreeze`, `/fsthaw`, and `/secrets` (tmpfs `/run/secrets`).
//! Binds on `AF_VSOCK` port 5000 when `BOXD_GUEST_LISTEN=vsock:5000`, or TCP for local tests.
//!
//! v2 hardening (B2/B4/B5/B11/B12):
//! - Each command spawns in its own process group (`process_group(0)`).
//! - Active `exec_id -> pgid` table enables `POST /exec/cancel` (`SIGTERM` -> `SIGKILL` to `-pgid`).
//! - Optional `timeout_secs` kills the whole process group and returns `timed_out: true` (exit `124`).
//! - Optional `detach: true` detaches stdio to `/dev/null` and returns immediately with `detached_pid`.

use std::collections::HashMap;
use std::ffi::CString;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{Json, Router, http::StatusCode, routing::{get, post}};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const SECRETS_DIR: &str = "/run/secrets";
const DATA_MOUNT: &str = "/data";
const MAX_CAPTURE_BYTES: usize = 2 * 1024 * 1024; // 2 MiB safety cap per stream

#[derive(Debug, Deserialize)]
struct ExecRequest {
    cmd: String,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    exec_id: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    detach: bool,
}

#[derive(Debug, Deserialize)]
struct CancelRequest {
    exec_id: String,
}

#[derive(Debug, Serialize)]
struct ExecResponse {
    exit_code: i32,
    stdout: String,
    stderr: String,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    exec_id: Option<String>,
    #[serde(default)]
    timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    detached_pid: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct SecretRequest {
    name: String,
    value: String,
}

static ACTIVE_EXECS: OnceLock<Arc<Mutex<HashMap<String, i32>>>> = OnceLock::new();
static EXEC_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn active_execs() -> &'static Arc<Mutex<HashMap<String, i32>>> {
    ACTIVE_EXECS.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
}

#[cfg(unix)]
fn kill_process_group(pgid: i32) {
    if pgid <= 0 {
        return;
    }
    // Send SIGTERM to the entire process group first, then escalate to SIGKILL.
    // SAFETY: libc::kill with negative pgid signals only that spawned process group.
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_millis(200));
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pgid: i32) {}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let app = Router::new()
        .route("/health", get(health))
        .route("/exec", post(exec_cmd))
        .route("/exec/cancel", post(cancel_exec))
        .route("/fsfreeze", post(fsfreeze))
        .route("/fsthaw", post(fsthaw))
        .route("/secrets", post(inject_secret));

    let listen = std::env::var("BOXD_GUEST_LISTEN").unwrap_or_else(|_| "127.0.0.1:5000".to_string());
    if let Some(port_str) = listen.strip_prefix("vsock:") {
        let port: u32 = port_str.parse()?;
        serve_vsock(port, app).await?;
    } else {
        let listener = tokio::net::TcpListener::bind(&listen).await?;
        tracing::info!("boxd-guest listening on tcp://{listen}");
        axum::serve(listener, app).await?;
    }
    Ok(())
}

async fn health() -> Json<serde_json::Value> {
    let active = active_execs().lock().map(|m| m.len()).unwrap_or(0);
    Json(serde_json::json!({ "status": "ok", "agent": "boxd-guest", "active_execs": active }))
}

fn build_shell_command(cmd_str: &str) -> Command {
    if Path::new("/bin/bash").is_file()
        && std::fs::canonicalize("/bin/bash")
            .map(|p| !p.ends_with("busybox"))
            .unwrap_or(false)
    {
        let mut c = Command::new("/bin/bash");
        c.arg("-lc").arg(cmd_str);
        c
    } else {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(cmd_str);
        c
    }
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> String {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < MAX_CAPTURE_BYTES {
                    let take = (MAX_CAPTURE_BYTES - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

async fn cancel_exec(Json(req): Json<CancelRequest>) -> (StatusCode, Json<serde_json::Value>) {
    let pgid = active_execs()
        .lock()
        .ok()
        .and_then(|mut m| m.remove(&req.exec_id));
    if let Some(pgid) = pgid {
        tokio::task::spawn_blocking(move || kill_process_group(pgid)).await.ok();
        (
            StatusCode::OK,
            Json(serde_json::json!({ "cancelled": true, "exec_id": req.exec_id, "pgid": pgid })),
        )
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "cancelled": false, "exec_id": req.exec_id })),
        )
    }
}

async fn exec_cmd(Json(req): Json<ExecRequest>) -> (StatusCode, Json<ExecResponse>) {
    let start = Instant::now();
    let exec_id = req.exec_id.unwrap_or_else(|| {
        let n = EXEC_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("ex-{n}")
    });

    let mut cmd = build_shell_command(&req.cmd);
    if let Some(wd) = req.workdir {
        cmd.current_dir(wd);
    } else if Path::new("/data/workspace").is_dir() {
        cmd.current_dir("/data/workspace");
    }

    #[cfg(unix)]
    cmd.process_group(0);

    if req.detach {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        return match cmd.spawn() {
            Ok(child) => {
                let pid = child.id();
                // Intentionally drop handle so detached process runs independently (reaped by init/tokio).
                tokio::spawn(async move {
                    let mut c = child;
                    let _ = c.wait().await;
                });
                (
                    StatusCode::OK,
                    Json(ExecResponse {
                        exit_code: 0,
                        stdout: format!("detached pid={}\n", pid.unwrap_or(0)),
                        stderr: String::new(),
                        duration_ms: start.elapsed().as_millis() as u64,
                        exec_id: Some(exec_id),
                        timed_out: false,
                        detached_pid: pid,
                    }),
                )
            }
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ExecResponse {
                    exit_code: -1,
                    stdout: String::new(),
                    stderr: err.to_string(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    exec_id: Some(exec_id),
                    timed_out: false,
                    detached_pid: None,
                }),
            ),
        };
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ExecResponse {
                    exit_code: -1,
                    stdout: String::new(),
                    stderr: err.to_string(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    exec_id: Some(exec_id),
                    timed_out: false,
                    detached_pid: None,
                }),
            );
        }
    };

    let pgid = child.id().unwrap_or(0) as i32;
    if pgid > 0 {
        if let Ok(mut map) = active_execs().lock() {
            map.insert(exec_id.clone(), pgid);
        }
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(p) => read_capped(p).await,
            None => String::new(),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(p) => read_capped(p).await,
            None => String::new(),
        }
    });

    let wait_res = match req.timeout_secs.filter(|&s| s > 0) {
        Some(secs) => match tokio::time::timeout(Duration::from_secs(secs), child.wait()).await {
            Ok(res) => Ok(res),
            Err(_) => {
                // Timeout reached: kill the entire process group to prevent orphaned zombies (B11).
                if pgid > 0 {
                    tokio::task::spawn_blocking(move || kill_process_group(pgid)).await.ok();
                }
                let _ = child.wait().await;
                Err(())
            }
        },
        None => Ok(child.wait().await),
    };

    if let Ok(mut map) = active_execs().lock() {
        map.remove(&exec_id);
    }

    let (timed_out, exit_code) = match wait_res {
        Ok(Ok(status)) => (false, status.code().unwrap_or(-1)),
        Ok(Err(_)) => (false, -1),
        Err(()) => (true, 124),
    };

    // Bound pipe drain after timeout/kill so lingering grandchildren cannot stall the response (B4/B11).
    let stdout = tokio::time::timeout(Duration::from_millis(500), stdout_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let mut stderr = tokio::time::timeout(Duration::from_millis(500), stderr_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    if timed_out {
        stderr.push_str("\n[boxd-guest] command timed out; process group terminated");
    }

    (
        StatusCode::OK,
        Json(ExecResponse {
            exit_code,
            stdout,
            stderr,
            duration_ms: start.elapsed().as_millis() as u64,
            exec_id: Some(exec_id),
            timed_out,
            detached_pid: None,
        }),
    )
}

async fn fsfreeze() -> (StatusCode, Json<serde_json::Value>) {
    match ioctl_fsfreeze(DATA_MOUNT, true) {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "frozen": true, "mount": DATA_MOUNT }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}

async fn fsthaw() -> (StatusCode, Json<serde_json::Value>) {
    match ioctl_fsfreeze(DATA_MOUNT, false) {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "frozen": false, "mount": DATA_MOUNT }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}

async fn inject_secret(Json(req): Json<SecretRequest>) -> (StatusCode, Json<serde_json::Value>) {
    if req.name.is_empty() || req.name.contains('/') || req.name.contains("..") {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "invalid secret name" })),
        );
    }
    if let Err(e) = tokio::fs::create_dir_all(SECRETS_DIR).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        );
    }
    let path = Path::new(SECRETS_DIR).join(&req.name);
    if let Err(e) = tokio::fs::write(&path, req.value.as_bytes()).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    (StatusCode::OK, Json(serde_json::json!({ "stored": path.to_string_lossy() })))
}

#[cfg(target_os = "linux")]
fn ioctl_fsfreeze(mount_path: &str, freeze: bool) -> anyhow::Result<()> {
    const FIFREEZE: libc::c_ulong = 0xC004_5877;
    const FITHAW: libc::c_ulong = 0xC004_5878;

    let cpath = CString::new(mount_path)?;
    // SAFETY: valid C string, O_RDONLY fd closed before returning.
    unsafe {
        let fd = libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let op = if freeze { FIFREEZE } else { FITHAW };
        let rc = libc::ioctl(fd, op, 0 as libc::c_int);
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if rc != 0 {
            return Err(err.into());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn ioctl_fsfreeze(_mount_path: &str, _freeze: bool) -> anyhow::Result<()> {
    anyhow::bail!("FIFREEZE/FITHAW is only supported on Linux")
}

#[cfg(target_os = "linux")]
async fn serve_vsock(port: u32, _app: Router) -> anyhow::Result<()> {
    use std::io::{Error, Write};
    use std::os::fd::FromRawFd;

    tracing::info!("boxd-guest listening on vsock://any:{port}");
    let listen_fd = tokio::task::spawn_blocking(move || -> anyhow::Result<std::fs::File> {
        // SAFETY: create, bind, and listen on AF_VSOCK stream socket.
        unsafe {
            let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return Err(Error::last_os_error().into());
            }
            let mut addr: libc::sockaddr_vm = std::mem::zeroed();
            addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
            addr.svm_port = port;
            addr.svm_cid = libc::VMADDR_CID_ANY;
            if libc::bind(
                fd,
                (&addr as *const libc::sockaddr_vm).cast(),
                std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
            ) != 0
            {
                let e = Error::last_os_error();
                libc::close(fd);
                return Err(e.into());
            }
            if libc::listen(fd, 64) != 0 {
                let e = Error::last_os_error();
                libc::close(fd);
                return Err(e.into());
            }
            Ok(std::fs::File::from_raw_fd(fd))
        }
    })
    .await??;

    let rt = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        use std::os::fd::AsRawFd;
        let raw_listen = listen_fd.as_raw_fd();
        loop {
            // SAFETY: accepting a new AF_VSOCK client fd from our live listener.
            let client_fd = unsafe { libc::accept(raw_listen, std::ptr::null_mut(), std::ptr::null_mut()) };
            if client_fd < 0 {
                continue;
            }
            let rt_clone = rt.clone();
            std::thread::spawn(move || {
                let mut stream = unsafe { std::fs::File::from_raw_fd(client_fd) };
                let Some((method, path, body)) = read_http_request(&mut stream) else {
                    return;
                };

                let (code, payload) = rt_clone.block_on(async {
                    match (method.as_str(), path.as_str()) {
                        ("GET", "/health") => {
                            let Json(v) = health().await;
                            (200, v)
                        }
                        ("POST", "/fsfreeze") => {
                            let (st, Json(v)) = fsfreeze().await;
                            (st.as_u16(), v)
                        }
                        ("POST", "/fsthaw") => {
                            let (st, Json(v)) = fsthaw().await;
                            (st.as_u16(), v)
                        }
                        ("POST", "/exec") => match serde_json::from_str::<ExecRequest>(&body) {
                            Ok(req) => {
                                let (st, Json(v)) = exec_cmd(Json(req)).await;
                                (st.as_u16(), serde_json::to_value(v).unwrap_or_default())
                            }
                            Err(e) => (400, serde_json::json!({"error": e.to_string()})),
                        },
                        ("POST", "/exec/cancel") => match serde_json::from_str::<CancelRequest>(&body) {
                            Ok(req) => {
                                let (st, Json(v)) = cancel_exec(Json(req)).await;
                                (st.as_u16(), v)
                            }
                            Err(e) => (400, serde_json::json!({"error": e.to_string()})),
                        },
                        ("POST", "/secrets") => match serde_json::from_str::<SecretRequest>(&body) {
                            Ok(req) => {
                                let (st, Json(v)) = inject_secret(Json(req)).await;
                                (st.as_u16(), v)
                            }
                            Err(e) => (400, serde_json::json!({"error": e.to_string()})),
                        },
                        _ => (404, serde_json::json!({"error": "not found"})),
                    }
                });
                let json_bytes = serde_json::to_vec(&payload).unwrap_or_default();
                let resp = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    json_bytes.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(&json_bytes);
                let _ = stream.flush();
            });
        }
    })
    .await?;
    Ok(())
}

/// Reads an HTTP/1.1 request completely across multiple `AF_VSOCK` recv chunks
/// by honoring `Content-Length` after the `\r\n\r\n` header terminator.
#[cfg(target_os = "linux")]
fn read_http_request(stream: &mut std::fs::File) -> Option<(String, String, String)> {
    use std::io::Read;

    let mut data = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: usize = 0;

    loop {
        if let Some(end) = header_end {
            if data.len() >= end + content_length {
                break;
            }
        }
        if data.len() > 4 * 1024 * 1024 {
            return None;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let end = pos + 4;
                let head = String::from_utf8_lossy(&data[..pos]);
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                header_end = Some(end);
            }
        }
    }

    let end = header_end?;
    let head = String::from_utf8_lossy(&data[..end - 4]);
    let first = head.lines().next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let body_end = (end + content_length).min(data.len());
    let body = String::from_utf8_lossy(&data[end..body_end]).to_string();
    Some((method, path, body))
}

#[cfg(not(target_os = "linux"))]
async fn serve_vsock(_port: u32, _app: Router) -> anyhow::Result<()> {
    anyhow::bail!("AF_VSOCK is only supported on Linux")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timeout_kills_process_group_and_returns_124() {
        let (_, Json(resp)) = exec_cmd(Json(ExecRequest {
            cmd: "sleep 30".into(),
            workdir: Some("/tmp".into()),
            exec_id: Some("test-timeout".into()),
            timeout_secs: Some(1),
            detach: false,
        }))
        .await;
        assert!(resp.timed_out);
        assert_eq!(resp.exit_code, 124);
        assert!(resp.duration_ms < 5000);
    }

    #[tokio::test]
    async fn detach_returns_immediately() {
        let (_, Json(resp)) = exec_cmd(Json(ExecRequest {
            cmd: "sleep 2".into(),
            workdir: Some("/tmp".into()),
            exec_id: Some("test-detach".into()),
            timeout_secs: None,
            detach: true,
        }))
        .await;
        assert_eq!(resp.exit_code, 0);
        assert!(resp.detached_pid.is_some());
        assert!(resp.duration_ms < 500);
    }
}
