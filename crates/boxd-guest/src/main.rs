//! Lightweight guest agent running inside L2 Firecracker MicroVMs.
//! Serves `/health`, `/exec`, `/fsfreeze`, `/fsthaw`, and `/secrets` (tmpfs `/run/secrets`).
//! Binds on `AF_VSOCK` port 5000 when `BOXD_GUEST_LISTEN=vsock:5000`, or TCP for local tests.

use std::ffi::CString;
use std::path::Path;
use std::process::Stdio;
use std::time::Instant;

use axum::{Json, Router, http::StatusCode, routing::{get, post}};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

const SECRETS_DIR: &str = "/run/secrets";
const DATA_MOUNT: &str = "/data";

#[derive(Debug, Deserialize)]
struct ExecRequest {
    cmd: String,
    #[serde(default)]
    workdir: Option<String>,
}

#[derive(Debug, Serialize)]
struct ExecResponse {
    exit_code: i32,
    stdout: String,
    stderr: String,
    duration_ms: u64,
}

#[derive(Debug, Deserialize)]
struct SecretRequest {
    name: String,
    value: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let app = Router::new()
        .route("/health", get(health))
        .route("/exec", post(exec_cmd))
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
    Json(serde_json::json!({ "status": "ok", "agent": "boxd-guest" }))
}

async fn exec_cmd(Json(req): Json<ExecRequest>) -> (StatusCode, Json<ExecResponse>) {
    let start = Instant::now();
    let mut cmd = if Path::new("/bin/bash").is_file()
        && std::fs::canonicalize("/bin/bash")
            .map(|p| !p.ends_with("busybox"))
            .unwrap_or(false)
    {
        let mut c = Command::new("/bin/bash");
        c.arg("-lc").arg(&req.cmd);
        c
    } else {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(&req.cmd);
        c
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(wd) = req.workdir {
        cmd.current_dir(wd);
    } else if Path::new("/data/workspace").is_dir() {
        cmd.current_dir("/data/workspace");
    }

    match cmd.output().await {
        Ok(out) => (
            StatusCode::OK,
            Json(ExecResponse {
                exit_code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
                duration_ms: start.elapsed().as_millis() as u64,
            }),
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ExecResponse {
                exit_code: -1,
                stdout: String::new(),
                stderr: err.to_string(),
                duration_ms: start.elapsed().as_millis() as u64,
            }),
        ),
    }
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
    // Prevent path traversal; Phase 1 keeps secrets strictly inside tmpfs `/run/secrets`.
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
    // FIFREEZE = _IOWR('X', 119, int) = 0xC004_5877
    // FITHAW   = _IOWR('X', 120, int) = 0xC004_5878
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
                        ("GET", "/health") => (200, serde_json::json!({"status": "ok", "agent": "boxd-guest"})),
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
