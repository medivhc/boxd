//! Dual CoW storage backend abstraction (`btrfs reflink` vs `ZFS zvol`)
//! with strict prohibition of sparse diffing on ZFS (ADR-004).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

const STORAGE_CMD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum StorageKind {
    BtrfsReflink,
    ZfsZvol,
    LocalCopyMock,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeHandle {
    pub id: String,
    pub path: PathBuf,
    pub kind: StorageKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotHandle {
    pub name: String,
    pub path: PathBuf,
    pub kind: StorageKind,
}

#[async_trait]
pub trait CoWBackend: Send + Sync {
    fn kind(&self) -> StorageKind;
    async fn create_base_volume(&self, project_id: &str, size_gib: u32) -> Result<VolumeHandle>;
    async fn snapshot(&self, vol: &VolumeHandle, snap_name: &str) -> Result<SnapshotHandle>;
    async fn clone_from_snapshot(&self, snap: &SnapshotHandle, vm_id: &str) -> Result<VolumeHandle>;
    async fn rollback(&self, vol: &VolumeHandle, snap: &SnapshotHandle) -> Result<()>;
    async fn destroy(&self, vol: &VolumeHandle) -> Result<()>;
}

async fn run_cmd_bounded(program: &str, args: &[&str], timeout: Duration) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .with_context(|| format!("{program} {:?} timed out after {timeout:?}", args))?
        .with_context(|| format!("failed to spawn {program}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{program} {:?} failed: {}", args, stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Checks if `path` is a btrfs subvolume root without requiring CAP_SYS_ADMIN
/// (modeled after `perplexityai/SPACE` `crates/l10_foundation/btrfs/src/lib.rs`).
#[cfg(target_os = "linux")]
pub fn is_btrfs_subvolume(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;
    const BTRFS_SUPER_MAGIC: i64 = 0x9123_683e;

    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_dir() || meta.ino() != BTRFS_FIRST_FREE_OBJECTID {
        return false;
    }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `statfs` writes into our valid stack buffer `buf`.
    unsafe {
        let mut buf: libc::statfs = std::mem::zeroed();
        if libc::statfs(cpath.as_ptr(), &mut buf) != 0 {
            return false;
        }
        buf.f_type == BTRFS_SUPER_MAGIC
    }
}

#[cfg(not(target_os = "linux"))]
pub fn is_btrfs_subvolume(_path: &Path) -> bool {
    false
}

/// `btrfs reflink` backend (zero ARC overhead, ideal for 15–32 GiB hosts).
#[derive(Debug, Clone)]
pub struct BtrfsReflinkBackend {
    pub root_dir: PathBuf,
}

impl BtrfsReflinkBackend {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self { root_dir: root_dir.into() }
    }

    fn base_path(&self, project_id: &str) -> PathBuf {
        self.root_dir.join("bases").join(format!("{project_id}.img"))
    }

    fn snap_path(&self, snap_name: &str) -> PathBuf {
        self.root_dir.join("snapshots").join(format!("{snap_name}.img"))
    }

    fn vm_path(&self, vm_id: &str) -> PathBuf {
        self.root_dir.join("vms").join(format!("{vm_id}.img"))
    }
}

#[async_trait]
impl CoWBackend for BtrfsReflinkBackend {
    fn kind(&self) -> StorageKind {
        StorageKind::BtrfsReflink
    }

    async fn create_base_volume(&self, project_id: &str, size_gib: u32) -> Result<VolumeHandle> {
        let path = self.base_path(project_id);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let f = std::fs::File::create(&path)?;
        f.set_len(u64::from(size_gib) * 1024 * 1024 * 1024)?;
        let path_str = path.to_string_lossy();
        run_cmd_bounded("mkfs.ext4", &["-F", "-q", "-L", "boxd-data", &path_str], Duration::from_secs(60)).await?;
        Ok(VolumeHandle {
            id: project_id.to_string(),
            path,
            kind: StorageKind::BtrfsReflink,
        })
    }

    async fn snapshot(&self, vol: &VolumeHandle, snap_name: &str) -> Result<SnapshotHandle> {
        let dst = self.snap_path(snap_name);
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let src_s = vol.path.to_string_lossy();
        let dst_s = dst.to_string_lossy();
        run_cmd_bounded("cp", &["--reflink=always", &src_s, &dst_s], STORAGE_CMD_TIMEOUT).await?;
        Ok(SnapshotHandle {
            name: snap_name.to_string(),
            path: dst,
            kind: StorageKind::BtrfsReflink,
        })
    }

    async fn clone_from_snapshot(&self, snap: &SnapshotHandle, vm_id: &str) -> Result<VolumeHandle> {
        let dst = self.vm_path(vm_id);
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let src_s = snap.path.to_string_lossy();
        let dst_s = dst.to_string_lossy();
        run_cmd_bounded("cp", &["--reflink=always", &src_s, &dst_s], STORAGE_CMD_TIMEOUT).await?;
        Ok(VolumeHandle {
            id: vm_id.to_string(),
            path: dst,
            kind: StorageKind::BtrfsReflink,
        })
    }

    async fn rollback(&self, vol: &VolumeHandle, snap: &SnapshotHandle) -> Result<()> {
        let tmp = vol.path.with_extension("img.rollback");
        let src_s = snap.path.to_string_lossy();
        let tmp_s = tmp.to_string_lossy();
        run_cmd_bounded("cp", &["--reflink=always", &src_s, &tmp_s], STORAGE_CMD_TIMEOUT).await?;
        tokio::fs::rename(&tmp, &vol.path).await?;
        Ok(())
    }

    async fn destroy(&self, vol: &VolumeHandle) -> Result<()> {
        if tokio::fs::try_exists(&vol.path).await? {
            tokio::fs::remove_file(&vol.path).await?;
        }
        Ok(())
    }
}

/// `ZFS zvol` backend. Strictly uses native `zfs snapshot` / `zfs clone` / `zfs rollback`
/// and NEVER performs sparse block diffing.
#[derive(Debug, Clone)]
pub struct ZfsZvolBackend {
    pub pool: String,
    pub dataset_prefix: String,
}

impl ZfsZvolBackend {
    pub fn new(pool: impl Into<String>, dataset_prefix: impl Into<String>) -> Self {
        Self {
            pool: pool.into(),
            dataset_prefix: dataset_prefix.into(),
        }
    }

    fn dev_path(dataset: &str) -> PathBuf {
        PathBuf::from(format!("/dev/zvol/{dataset}"))
    }
}

#[async_trait]
impl CoWBackend for ZfsZvolBackend {
    fn kind(&self) -> StorageKind {
        StorageKind::ZfsZvol
    }

    async fn create_base_volume(&self, project_id: &str, size_gib: u32) -> Result<VolumeHandle> {
        let ds = format!("{}/{}/base-{project_id}", self.pool, self.dataset_prefix);
        let size = format!("{size_gib}G");
        run_cmd_bounded(
            "zfs",
            &[
                "create",
                "-p",
                "-s",
                "-V",
                &size,
                "-o",
                "volblocksize=4K",
                "-o",
                "compression=lz4",
                "-o",
                "sync=disabled",
                &ds,
            ],
            STORAGE_CMD_TIMEOUT,
        )
        .await?;
        let dev = Self::dev_path(&ds);
        let dev_s = dev.to_string_lossy();
        run_cmd_bounded("mkfs.ext4", &["-F", "-q", "-L", "boxd-data", &dev_s], Duration::from_secs(60)).await?;
        Ok(VolumeHandle {
            id: ds,
            path: dev,
            kind: StorageKind::ZfsZvol,
        })
    }

    async fn snapshot(&self, vol: &VolumeHandle, snap_name: &str) -> Result<SnapshotHandle> {
        let full = format!("{}@{snap_name}", vol.id);
        run_cmd_bounded("zfs", &["snapshot", &full], STORAGE_CMD_TIMEOUT).await?;
        Ok(SnapshotHandle {
            name: full.clone(),
            path: Self::dev_path(&full),
            kind: StorageKind::ZfsZvol,
        })
    }

    async fn clone_from_snapshot(&self, snap: &SnapshotHandle, vm_id: &str) -> Result<VolumeHandle> {
        let ds = format!("{}/{}/vm-{vm_id}", self.pool, self.dataset_prefix);
        run_cmd_bounded(
            "zfs",
            &["clone", "-p", "-o", "sync=disabled", &snap.name, &ds],
            STORAGE_CMD_TIMEOUT,
        )
        .await?;
        Ok(VolumeHandle {
            id: ds.clone(),
            path: Self::dev_path(&ds),
            kind: StorageKind::ZfsZvol,
        })
    }

    async fn rollback(&self, _vol: &VolumeHandle, snap: &SnapshotHandle) -> Result<()> {
        run_cmd_bounded("zfs", &["rollback", "-r", &snap.name], STORAGE_CMD_TIMEOUT).await?;
        Ok(())
    }

    async fn destroy(&self, vol: &VolumeHandle) -> Result<()> {
        run_cmd_bounded("zfs", &["destroy", "-r", &vol.id], STORAGE_CMD_TIMEOUT).await?;
        Ok(())
    }
}

/// Lightweight local file-copy backend for unit/integration tests on non-btrfs/non-zfs hosts.
#[derive(Debug, Clone)]
pub struct LocalCopyMockBackend {
    pub root_dir: PathBuf,
}

impl LocalCopyMockBackend {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self { root_dir: root_dir.into() }
    }
}

#[async_trait]
impl CoWBackend for LocalCopyMockBackend {
    fn kind(&self) -> StorageKind {
        StorageKind::LocalCopyMock
    }

    async fn create_base_volume(&self, project_id: &str, size_gib: u32) -> Result<VolumeHandle> {
        let path = self.root_dir.join("bases").join(format!("{project_id}.img"));
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&path, format!("mock-base:{project_id}:{size_gib}G")).await?;
        Ok(VolumeHandle { id: project_id.to_string(), path, kind: StorageKind::LocalCopyMock })
    }

    async fn snapshot(&self, vol: &VolumeHandle, snap_name: &str) -> Result<SnapshotHandle> {
        let path = self.root_dir.join("snapshots").join(format!("{snap_name}.img"));
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::copy(&vol.path, &path).await?;
        Ok(SnapshotHandle { name: snap_name.to_string(), path, kind: StorageKind::LocalCopyMock })
    }

    async fn clone_from_snapshot(&self, snap: &SnapshotHandle, vm_id: &str) -> Result<VolumeHandle> {
        let path = self.root_dir.join("vms").join(format!("{vm_id}.img"));
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::copy(&snap.path, &path).await?;
        Ok(VolumeHandle { id: vm_id.to_string(), path, kind: StorageKind::LocalCopyMock })
    }

    async fn rollback(&self, vol: &VolumeHandle, snap: &SnapshotHandle) -> Result<()> {
        tokio::fs::copy(&snap.path, &vol.path).await?;
        Ok(())
    }

    async fn destroy(&self, vol: &VolumeHandle) -> Result<()> {
        if tokio::fs::try_exists(&vol.path).await? {
            tokio::fs::remove_file(&vol.path).await?;
        }
        Ok(())
    }
}

/// Returns `(apparent_bytes, actual_bytes)` for a file (following symlinks).
/// On Unix, `actual_bytes` is `st_blocks * 512`. Note: on btrfs with reflinks,
/// `st_blocks * 512` reflects allocated blocks per file (shared extents are counted per volume).
pub fn file_disk_usage(path: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    if !meta.is_file() {
        return (0, 0);
    }
    let apparent = meta.len();
    #[cfg(unix)]
    let actual = {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    };
    #[cfg(not(unix))]
    let actual = apparent;
    (apparent, actual)
}

/// Returns apparent file size (`len()`) or `0` if missing/non-file.
pub fn file_apparent_bytes(path: &Path) -> u64 {
    file_disk_usage(path).0
}

/// Returns physical allocated disk size (`st_blocks * 512` on Unix) or `0` if missing/non-file.
pub fn file_actual_bytes(path: &Path) -> u64 {
    file_disk_usage(path).1
}

/// Recursively computes the sum of file `len()` bytes under `dir` (0 if missing or unreadable).
pub fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(dir_size_bytes(&p));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn disk_usage_and_dir_size_helpers_work() {
        let base = std::env::temp_dir().join(format!("boxd-storage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();

        let f1 = base.join("a.img");
        {
            let mut file = std::fs::File::create(&f1).unwrap();
            file.write_all(&vec![0xabu8; 8192]).unwrap();
            file.sync_all().unwrap();
        }
        let (app, act) = file_disk_usage(&f1);
        assert_eq!(app, 8192);
        assert!(act >= 8192);
        assert_eq!(file_apparent_bytes(&f1), 8192);
        assert_eq!(file_actual_bytes(&f1), act);

        let f2 = base.join("sub/b.bin");
        std::fs::write(&f2, b"hello").unwrap();
        assert_eq!(dir_size_bytes(&base), 8192 + 5);
        assert_eq!(dir_size_bytes(&base.join("nonexistent")), 0);
        assert_eq!(file_disk_usage(&base.join("nonexistent")), (0, 0));

        let _ = std::fs::remove_dir_all(&base);
    }
}
