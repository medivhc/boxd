use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Minimum required Firecracker version per boxd v1.2 baseline.
pub const MIN_FIRECRACKER_VERSION: (u32, u32, u32) = (1, 19, 0);
/// Minimum required sccache version per boxd v1.2 baseline.
pub const MIN_SCCACHE_VERSION: (u32, u32, u32) = (0, 21, 0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootSource {
    pub kernel_image_path: PathBuf,
    pub boot_args: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveConfig {
    pub drive_id: String,
    pub path_on_host: PathBuf,
    pub is_root_device: bool,
    pub is_read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineConfig {
    pub vcpu_count: u32,
    pub mem_size_mib: u32,
    pub smt: bool,
    pub track_dirty_pages: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VsockConfig {
    pub guest_cid: u32,
    pub uds_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkInterface {
    pub iface_id: String,
    pub guest_mac: String,
    pub host_dev_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirecrackerVmConfig {
    #[serde(rename = "boot-source")]
    pub boot_source: BootSource,
    pub drives: Vec<DriveConfig>,
    #[serde(rename = "machine-config")]
    pub machine_config: MachineConfig,
    pub vsock: VsockConfig,
    #[serde(rename = "network-interfaces", skip_serializing_if = "Vec::is_empty")]
    pub network_interfaces: Vec<NetworkInterface>,
}

impl FirecrackerVmConfig {
    /// Builds the standard dual-disk boxd MicroVM configuration:
    /// shared read-only `dev-full.ext4` rootfs + per-VM CoW writable `/data` disk.
    pub fn dual_disk(
        kernel_path: impl AsRef<Path>,
        rootfs_ext4: impl AsRef<Path>,
        data_disk: impl AsRef<Path>,
        vsock_uds: impl AsRef<Path>,
        guest_cid: u32,
        vcpu_count: u32,
        mem_size_mib: u32,
        tap: Option<NetworkInterface>,
    ) -> anyhow::Result<Self> {
        let uds_str = vsock_uds.as_ref().to_string_lossy();
        // Linux sockaddr_un sun_path limit is 108 bytes including NUL terminator.
        if uds_str.len() >= 107 {
            anyhow::bail!(
                "vsock UDS path exceeds sockaddr_un limit ({} >= 107): {}",
                uds_str.len(),
                uds_str
            );
        }

        Ok(Self {
            boot_source: BootSource {
                kernel_image_path: kernel_path.as_ref().to_path_buf(),
                boot_args: "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda ro init=/sbin/boxd-init".to_string(),
            },
            drives: vec![
                DriveConfig {
                    drive_id: "rootfs".to_string(),
                    path_on_host: rootfs_ext4.as_ref().to_path_buf(),
                    is_root_device: true,
                    is_read_only: true,
                },
                DriveConfig {
                    drive_id: "data".to_string(),
                    path_on_host: data_disk.as_ref().to_path_buf(),
                    is_root_device: false,
                    is_read_only: false,
                },
            ],
            machine_config: MachineConfig {
                vcpu_count,
                mem_size_mib,
                smt: true,
                track_dirty_pages: true,
            },
            vsock: VsockConfig {
                guest_cid,
                uds_path: vsock_uds.as_ref().to_path_buf(),
            },
            network_interfaces: tap.into_iter().collect(),
        })
    }
}

/// Validates a semantic version string (with optional leading 'v') against a minimum floor.
pub fn check_min_version(raw: &str, min: (u32, u32, u32)) -> anyhow::Result<(u32, u32, u32)> {
    let trimmed = raw.trim().trim_start_matches('v');
    let core = trimmed.split(['-', '+']).next().unwrap_or(trimmed);
    let mut parts = core.split('.');
    let major: u32 = parts.next().unwrap_or("0").parse()?;
    let minor: u32 = parts.next().unwrap_or("0").parse()?;
    let patch: u32 = parts.next().unwrap_or("0").parse()?;
    let parsed = (major, minor, patch);
    if parsed < min {
        anyhow::bail!(
            "version {}.{}.{} is below required minimum {}.{}.{}",
            major, minor, patch, min.0, min.1, min.2
        );
    }
    Ok(parsed)
}

/// Validates and normalizes an image name (`"android-build-v1"` or `"android-build-v1.ext4"`).
/// Rejects path separators, `..`, leading dots, or characters outside `[A-Za-z0-9._-]`.
pub fn validate_image_filename(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("image name must not be empty");
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        anyhow::bail!("invalid image name '{trimmed}': path traversal is not allowed");
    }
    if trimmed.starts_with('.') {
        anyhow::bail!("invalid image name '{trimmed}': must not start with '.'");
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        anyhow::bail!("invalid image name '{trimmed}': allowed characters are [A-Za-z0-9._-]");
    }
    if trimmed.ends_with(".ext4") {
        if trimmed.len() <= 5 {
            anyhow::bail!("invalid image name '{trimmed}'");
        }
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}.ext4"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_version_redlines() {
        assert!(check_min_version("v1.19.0", MIN_FIRECRACKER_VERSION).is_ok());
        assert!(check_min_version("1.18.0", MIN_FIRECRACKER_VERSION).is_err());
        assert!(check_min_version("sccache 0.21.0", MIN_SCCACHE_VERSION).is_err());
        assert!(check_min_version("v0.21.0", MIN_SCCACHE_VERSION).is_ok());
    }

    #[test]
    fn rejects_long_vsock_path() {
        let long = format!("/run/boxd/{}/vsock.sock", "a".repeat(100));
        let err = FirecrackerVmConfig::dual_disk(
            "/k", "/r", "/d", &long, 1001, 2, 2048, None,
        );
        assert!(err.is_err());
    }
}
