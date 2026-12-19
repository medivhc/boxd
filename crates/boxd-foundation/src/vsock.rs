//! Firecracker host-initiated vsock handshake (`CONNECT <port>\n` -> `OK <host_port>\n`),
//! modeled after `trailofbits/coop` (`src/vsock_proxy.rs`) and `e2b-dev/runtime` (`envd_vsock.go`).

use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use thiserror::Error;

pub const DEFAULT_GUEST_PORT: u32 = 5000;
const MAX_RESPONSE_LEN: usize = 64;

#[derive(Debug, Error)]
pub enum VsockError {
    #[error("vsock guest port refused (closed before OK reply)")]
    Refused,
    #[error("vsock handshake invalid response: {0}")]
    InvalidHandshake(String),
    #[error("vsock connect timed out after {0:?}")]
    Timeout(Duration),
    #[error("vsock io error: {0}")]
    Io(#[from] io::Error),
}

impl VsockError {
    /// Returns true for errors that retrying during VM boot cannot fix.
    /// Per `e2b-dev/runtime` (`envd_vsock.go`), an immediate EOF on `CONNECT`
    /// simply means the guest listener has not started yet (transient).
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::Refused | Self::Timeout(_) => false,
            Self::InvalidHandshake(_) => true,
            Self::Io(err) => matches!(
                err.raw_os_error(),
                Some(libc::EACCES | libc::EPERM | libc::ENOTDIR | libc::ELOOP | libc::ENAMETOOLONG)
            ),
        }
    }
}

/// Parses Firecracker's `OK <host_port>\n` reply.
pub fn parse_connect_response(bytes: &[u8]) -> Result<u32, VsockError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| VsockError::InvalidHandshake("non-utf8 reply".to_string()))?;
    let line = text
        .strip_suffix('\n')
        .ok_or_else(|| VsockError::InvalidHandshake(format!("missing newline: {text:?}")))?;
    let port_str = line
        .strip_prefix("OK ")
        .ok_or_else(|| VsockError::InvalidHandshake(format!("unexpected prefix: {line:?}")))?;
    port_str
        .parse::<u32>()
        .map_err(|_| VsockError::InvalidHandshake(format!("invalid host port: {port_str:?}")))
}

/// Connects to a Firecracker base Unix socket and completes the hybrid vsock handshake.
pub fn connect_vsock(
    socket_path: &Path,
    guest_port: NonZeroU32,
    timeout: Duration,
) -> Result<UnixStream, VsockError> {
    let deadline = Instant::now() + timeout;
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(remaining(deadline, timeout)?))?;
    stream.set_write_timeout(Some(remaining(deadline, timeout)?))?;

    let req = format!("CONNECT {guest_port}\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut resp = Vec::with_capacity(MAX_RESPONSE_LEN);
    let mut byte = [0u8; 1];
    loop {
        if resp.len() >= MAX_RESPONSE_LEN {
            return Err(VsockError::InvalidHandshake(format!(
                "response exceeded {MAX_RESPONSE_LEN} bytes"
            )));
        }
        stream.set_read_timeout(Some(remaining(deadline, timeout)?))?;
        let n = stream.read(&mut byte)?;
        if n == 0 {
            return Err(VsockError::Refused);
        }
        resp.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }

    parse_connect_response(&resp)?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    Ok(stream)
}

fn remaining(deadline: Instant, total: Duration) -> Result<Duration, VsockError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(VsockError::Timeout(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_invalid_replies() {
        assert_eq!(parse_connect_response(b"OK 1073741824\n").unwrap(), 1073741824);
        assert!(parse_connect_response(b"OK 123").is_err());
        assert!(parse_connect_response(b"ERR nope\n").is_err());
        assert!(parse_connect_response(b"OK abc\n").is_err());
    }
}
