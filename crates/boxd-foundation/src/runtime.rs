//! Firecracker MicroVM lifecycle manager (`start`, `wait_ready`, `exec`, `with_fsfreeze`, `stop`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::firecracker::{FirecrackerVmConfig, NetworkInterface, validate_image_filename};
use crate::guest_client::{GuestExecRequest, GuestExecResponse, GuestVsockClient};
use crate::net::{guest_ip_for_slot, guest_mac_for_slot, tap_name_for_vm};
use crate::storage::file_disk_usage;
use crate::vsock::VsockError;

const READY_TIMEOUT: Duration = Duration::from_secs(15);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(50);
const DEFAULT_TAP_POOL_SIZE: usize = 4;

#[derive(Debug, Clone)]
pub struct FirecrackerPaths {
    pub firecracker_bin: PathBuf,
    pub kernel_path: PathBuf,
    pub rootfs_ext4: PathBuf,
    /// Directory containing selectable `*.ext4` rootfs images (defaults to `/var/lib/boxd/images` or `BOXD_IMAGES_DIR`).
    pub images_dir: PathBuf,
    pub runtime_dir: PathBuf,
    /// Optional L1 bridge (e.g. `br-boxd-l2`). When set, each VM receives a dedicated
    /// `tap` device attached to this bridge and a deterministic `172.16.0.x/24` IPv4 address.
    pub l2_bridge: Option<String>,
    pub l2_gateway_ip: String,
    /// Pre-warmed idle `tap` interfaces kept attached to `l2_bridge` for fast claim.
    pub tap_pool_size: usize,
    /// Directory storing **same-VM-only** compressed Firecracker memory snapshots (`0700`).
    pub mem_snapshot_dir: PathBuf,
}

impl Default for FirecrackerPaths {
    fn default() -> Self {
        let rootfs_ext4 = PathBuf::from("/var/lib/boxd/images/boxd-guest-rootfs.ext4");
        let images_dir = rootfs_ext4
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/var/lib/boxd/images"));
        Self {
            firecracker_bin: PathBuf::from("/usr/local/bin/firecracker"),
            kernel_path: PathBuf::from("/var/lib/boxd/kernels/vmlinux-fc-x86_64"),
            rootfs_ext4,
            images_dir,
            runtime_dir: PathBuf::from("/run/boxd/vms"),
            l2_bridge: None,
            l2_gateway_ip: "172.16.0.1".to_string(),
            tap_pool_size: DEFAULT_TAP_POOL_SIZE,
            mem_snapshot_dir: PathBuf::from("/var/lib/boxd/storage/mem-snapshots"),
        }
    }
}

impl FirecrackerPaths {
    /// Resolves `images_dir` from `BOXD_IMAGES_DIR` env var or `rootfs_ext4.parent()`.
    pub fn resolve_images_dir_from_env(&mut self) {
        if let Ok(v) = std::env::var("BOXD_IMAGES_DIR") {
            if !v.trim().is_empty() {
                self.images_dir = PathBuf::from(v.trim());
                return;
            }
        }
        if let Some(parent) = self.rootfs_ext4.parent() {
            if !parent.as_os_str().is_empty() {
                self.images_dir = parent.to_path_buf();
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ImageInfo {
    pub name: String,
    pub filename: String,
    pub path: PathBuf,
    pub apparent_bytes: u64,
    pub actual_bytes: u64,
    pub is_default: bool,
}

pub struct RunningVm {
    pub vm_id: String,
    pub guest_cid: u32,
    pub net_slot: Option<u8>,
    pub tap_name: Option<String>,
    pub guest_ip: Option<String>,
    pub vm_dir: PathBuf,
    pub api_sock: PathBuf,
    pub vsock_uds: PathBuf,
    pub client: GuestVsockClient,
    child: Child,
}

impl RunningVm {
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn stop(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if let Some(ref tap) = self.tap_name {
            let _ = cleanup_tap(tap).await;
        }
        let _ = tokio::fs::remove_dir_all(&self.vm_dir).await;
    }

    pub async fn stop_keep_tap(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        let _ = tokio::fs::remove_dir_all(&self.vm_dir).await;
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct MemSnapshotMeta {
    vm_id: String,
    guest_cid: u32,
    net_slot: Option<u8>,
    tap_name: Option<String>,
    guest_ip: Option<String>,
    vm_dir: PathBuf,
    created_at_unix: i64,
}

async fn setup_tap(bridge: &str, tap_name: &str) -> Result<()> {
    let _ = Command::new("ip").args(["link", "del", tap_name]).output().await;
    for args in [
        vec!["tuntap", "add", "dev", tap_name, "mode", "tap"],
        vec!["link", "set", tap_name, "master", bridge],
        vec!["link", "set", tap_name, "up"],
    ] {
        let out = Command::new("ip")
            .args(&args)
            .output()
            .await
            .with_context(|| format!("failed to run ip {:?}", args))?;
        if !out.status.success() {
            let _ = cleanup_tap(tap_name).await;
            bail!(
                "ip {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
    Ok(())
}

async fn cleanup_tap(tap_name: &str) -> Result<()> {
    let _ = Command::new("ip").args(["link", "del", tap_name]).output().await;
    Ok(())
}

/// Manages active Firecracker child processes and vsock clients inside L1.
#[derive(Clone)]
pub struct FirecrackerManager {
    paths: FirecrackerPaths,
    vms: Arc<Mutex<HashMap<String, RunningVm>>>,
    next_cid: Arc<Mutex<u32>>,
    used_slots: Arc<Mutex<HashSet<u8>>>,
    tap_pool: Arc<Mutex<Vec<String>>>,
    next_pool_idx: Arc<Mutex<u32>>,
    pinned_ssh_vm: Arc<Mutex<Option<String>>>,
}

impl FirecrackerManager {
    pub fn new(paths: FirecrackerPaths) -> Self {
        Self {
            paths,
            vms: Arc::new(Mutex::new(HashMap::new())),
            next_cid: Arc::new(Mutex::new(1001)),
            used_slots: Arc::new(Mutex::new(HashSet::new())),
            tap_pool: Arc::new(Mutex::new(Vec::new())),
            next_pool_idx: Arc::new(Mutex::new(0)),
            pinned_ssh_vm: Arc::new(Mutex::new(None)),
        }
    }

    /// Pre-creates up to `paths.tap_pool_size` idle `tap` interfaces attached to `l2_bridge`.
    pub async fn warm_tap_pool(&self) {
        let Some(ref bridge) = self.paths.l2_bridge else {
            return;
        };
        let target = self.paths.tap_pool_size;
        loop {
            let cur = self.tap_pool.lock().await.len();
            if cur >= target {
                break;
            }
            let idx = {
                let mut g = self.next_pool_idx.lock().await;
                let v = *g;
                *g = g.wrapping_add(1);
                v
            };
            let tap = format!("bxpool{idx}");
            if let Err(e) = setup_tap(bridge, &tap).await {
                tracing::warn!(%tap, error = %e, "failed to pre-warm tap interface");
                break;
            }
            self.tap_pool.lock().await.push(tap);
        }
    }

    async fn acquire_tap(&self, bridge: &str, vm_id: &str) -> Result<String> {
        if let Some(tap) = self.tap_pool.lock().await.pop() {
            // Replenish asynchronously when idle pool drops below target.
            let mgr = self.clone();
            tokio::spawn(async move {
                mgr.warm_tap_pool().await;
            });
            return Ok(tap);
        }
        let tap = tap_name_for_vm(vm_id)?;
        setup_tap(bridge, &tap).await?;
        Ok(tap)
    }

    async fn release_tap(&self, tap: &str) {
        if self.paths.l2_bridge.is_some() {
            let mut pool = self.tap_pool.lock().await;
            if pool.len() < self.paths.tap_pool_size && tap.starts_with("bxpool") {
                pool.push(tap.to_string());
                return;
            }
        }
        let _ = cleanup_tap(tap).await;
    }

    pub async fn cleanup_tap_pool(&self) {
        let taps: Vec<String> = {
            let mut pool = self.tap_pool.lock().await;
            pool.drain(..).collect()
        };
        for tap in taps {
            let _ = cleanup_tap(&tap).await;
        }
    }

    pub async fn tap_pool_available(&self) -> usize {
        self.tap_pool.lock().await.len()
    }

    pub fn tap_pool_capacity(&self) -> usize {
        self.paths.tap_pool_size
    }

    async fn alloc_slot(&self) -> Result<u8> {
        let mut guard = self.used_slots.lock().await;
        for slot in 2u8..=250u8 {
            if guard.insert(slot) {
                return Ok(slot);
            }
        }
        bail!("no free L2 IPv4 slots left on bridge (2..=250 exhausted)");
    }

    async fn free_slot(&self, slot: Option<u8>) {
        if let Some(s) = slot {
            self.used_slots.lock().await.remove(&s);
        }
    }

    pub fn paths(&self) -> &FirecrackerPaths {
        &self.paths
    }

    /// Resolves an optional image name (e.g. `"android-build-v1"` or `"android-build-v1.ext4"`)
    /// to an existing rootfs path. `None` / `""` / `"default"` returns the configured default rootfs.
    pub fn resolve_rootfs_path(&self, image: Option<&str>) -> Result<PathBuf> {
        let Some(raw) = image else {
            return Ok(self.paths.rootfs_ext4.clone());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "default" {
            return Ok(self.paths.rootfs_ext4.clone());
        }
        let filename = validate_image_filename(trimmed)?;
        let candidate = self.paths.images_dir.join(&filename);
        let meta = std::fs::metadata(&candidate).with_context(|| {
            format!(
                "rootfs image '{trimmed}' not found at {}",
                candidate.display()
            )
        })?;
        if !meta.is_file() {
            bail!(
                "rootfs image '{trimmed}' at {} is not a regular file",
                candidate.display()
            );
        }
        Ok(candidate)
    }

    /// Scans `paths.images_dir` for `*.ext4` images (following symlinks via `std::fs::metadata`).
    pub fn list_images(&self) -> Vec<ImageInfo> {
        let Ok(rd) = std::fs::read_dir(&self.paths.images_dir) else {
            return Vec::new();
        };
        let default_canon = std::fs::canonicalize(&self.paths.rootfs_ext4).ok();
        let default_name = self
            .paths
            .rootfs_ext4
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");

        let mut items = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            let Some(filename) = path.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
                continue;
            };
            if !filename.ends_with(".ext4") {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let name = filename.strip_suffix(".ext4").unwrap_or(&filename).to_string();
            let (apparent_bytes, actual_bytes) = file_disk_usage(&path);
            let is_default = path == self.paths.rootfs_ext4
                || filename == default_name
                || default_canon
                    .as_ref()
                    .and_then(|dc| std::fs::canonicalize(&path).ok().map(|pc| &pc == dc))
                    .unwrap_or(false);
            items.push(ImageInfo {
                name,
                filename,
                path,
                apparent_bytes,
                actual_bytes,
                is_default,
            });
        }
        items.sort_by(|a, b| a.name.cmp(&b.name));
        items
    }

    pub async fn start_vm(
        &self,
        vm_id: &str,
        data_disk: &Path,
        vcpus: u32,
        mem_mib: u32,
    ) -> Result<GuestVsockClient> {
        self.start_vm_with_rootfs(vm_id, data_disk, vcpus, mem_mib, None)
            .await
    }

    pub async fn start_vm_with_rootfs(
        &self,
        vm_id: &str,
        data_disk: &Path,
        vcpus: u32,
        mem_mib: u32,
        rootfs_override: Option<&Path>,
    ) -> Result<GuestVsockClient> {
        let vm_dir = self.paths.runtime_dir.join(vm_id);
        let _ = tokio::fs::remove_dir_all(&vm_dir).await;
        tokio::fs::create_dir_all(&vm_dir).await?;

        let api_sock = vm_dir.join("api.sock");
        let vsock_uds = vm_dir.join("vsock.sock");
        let cfg_path = vm_dir.join("config.json");
        let console_path = vm_dir.join("console.log");

        let cid = {
            let mut guard = self.next_cid.lock().await;
            let c = *guard;
            *guard = guard.saturating_add(1);
            c
        };

        let (net_slot, tap_iface, guest_ip) = if let Some(ref bridge) = self.paths.l2_bridge {
            let slot = self.alloc_slot().await?;
            let tap = match self.acquire_tap(bridge, vm_id).await {
                Ok(t) => t,
                Err(e) => {
                    self.free_slot(Some(slot)).await;
                    return Err(e);
                }
            };
            let mac = guest_mac_for_slot(slot)?;
            let ip = guest_ip_for_slot(slot)?;
            (
                Some(slot),
                Some(NetworkInterface {
                    iface_id: "eth0".to_string(),
                    guest_mac: mac,
                    host_dev_name: tap,
                }),
                Some(ip),
            )
        } else {
            (None, None, None)
        };
        let tap_name_opt = tap_iface.as_ref().map(|t| t.host_dev_name.clone());

        let rootfs_path = rootfs_override.unwrap_or(&self.paths.rootfs_ext4);
        let mut cfg = match FirecrackerVmConfig::dual_disk(
            &self.paths.kernel_path,
            rootfs_path,
            data_disk,
            &vsock_uds,
            cid,
            vcpus,
            mem_mib,
            tap_iface,
        ) {
            Ok(c) => c,
            Err(e) => {
                if let Some(ref t) = tap_name_opt {
                    let _ = cleanup_tap(t).await;
                }
                self.free_slot(net_slot).await;
                return Err(e);
            }
        };
        let ip_arg = match guest_ip {
            Some(ref ip) => format!(
                " ip={ip}::{gw}:255.255.255.0::eth0:off",
                gw = self.paths.l2_gateway_ip
            ),
            None => String::new(),
        };
        cfg.boot_source.boot_args = format!(
            "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda ro init=/sbin/boxd-init{ip_arg}"
        );

        let cfg_bytes = serde_json::to_vec_pretty(&cfg)?;
        tokio::fs::write(&cfg_path, cfg_bytes).await?;

        let log_file = std::fs::File::create(&console_path)?;
        let log_err = log_file.try_clone()?;

        let mut child = match Command::new(&self.paths.firecracker_bin)
            .args(["--api-sock"])
            .arg(&api_sock)
            .args(["--config-file"])
            .arg(&cfg_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .kill_on_drop(true)
            .spawn()
        {
            Ok(ch) => ch,
            Err(e) => {
                if let Some(ref t) = tap_name_opt {
                    let _ = cleanup_tap(t).await;
                }
                self.free_slot(net_slot).await;
                return Err(e)
                    .with_context(|| format!("failed to spawn {}", self.paths.firecracker_bin.display()));
            }
        };

        let client = GuestVsockClient::new(&vsock_uds);
        let start = Instant::now();
        let mut last_err = String::new();
        let mut ready = false;
        while start.elapsed() < READY_TIMEOUT {
            if let Ok(Some(status)) = child.try_wait() {
                if let Some(ref t) = tap_name_opt {
                    let _ = cleanup_tap(t).await;
                }
                self.free_slot(net_slot).await;
                bail!("firecracker exited early with {status} (see {})", console_path.display());
            }
            if vsock_uds.exists() {
                match client.health().await {
                    Ok(_) => {
                        ready = true;
                        break;
                    }
                    Err(e) => {
                        if let Some(ve) = e.downcast_ref::<VsockError>() {
                            if ve.is_permanent() {
                                let _ = child.kill().await;
                                if let Some(ref t) = tap_name_opt {
                                    let _ = cleanup_tap(t).await;
                                }
                                self.free_slot(net_slot).await;
                                return Err(e).context("permanent vsock readiness error");
                            }
                        }
                        last_err = format!("{e:#}");
                    }
                }
            }
            tokio::time::sleep(READY_POLL_INTERVAL).await;
        }
        if !ready {
            let _ = child.kill().await;
            let _ = child.wait().await;
            if let Some(ref t) = tap_name_opt {
                let _ = cleanup_tap(t).await;
            }
            self.free_slot(net_slot).await;
            bail!(
                "timed out waiting for boxd-guest vsock health on {vm_id} after {READY_TIMEOUT:?} (last_err={last_err})"
            );
        }

        let mut guard = self.vms.lock().await;
        if let Some(mut old) = guard.remove(vm_id) {
            let old_slot = old.net_slot;
            old.stop().await;
            if let Some(s) = old_slot {
                self.used_slots.lock().await.remove(&s);
            }
        }
        guard.insert(
            vm_id.to_string(),
            RunningVm {
                vm_id: vm_id.to_string(),
                guest_cid: cid,
                net_slot,
                tap_name: tap_name_opt,
                guest_ip,
                vm_dir,
                api_sock,
                vsock_uds,
                client: client.clone(),
                child,
            },
        );
        Ok(client)
    }

    pub async fn client_for(&self, vm_id: &str) -> Option<GuestVsockClient> {
        let guard = self.vms.lock().await;
        guard.get(vm_id).map(|v| v.client.clone())
    }

    pub async fn guest_ip_for(&self, vm_id: &str) -> Option<String> {
        let guard = self.vms.lock().await;
        guard.get(vm_id).and_then(|v| v.guest_ip.clone())
    }

    /// Pins the dynamic `boxd-ssh` TCP relay to a specific VM id (`B8`).
    pub async fn pin_ssh_vm(&self, vm_id: &str) {
        *self.pinned_ssh_vm.lock().await = Some(vm_id.to_string());
    }

    pub async fn clear_pinned_ssh_vm(&self) {
        *self.pinned_ssh_vm.lock().await = None;
    }

    pub async fn pinned_ssh_vm(&self) -> Option<String> {
        self.pinned_ssh_vm.lock().await.clone()
    }

    /// Returns the guest IP of the pinned VM (if set and running), otherwise the most recently active running VM.
    pub async fn latest_guest_ip(&self) -> Option<String> {
        let pinned = self.pinned_ssh_vm.lock().await.clone();
        let guard = self.vms.lock().await;
        if let Some(ref pid) = pinned {
            if let Some(ip) = guard.get(pid).and_then(|v| v.guest_ip.clone()) {
                return Some(ip);
            }
        }
        guard
            .values()
            .max_by_key(|v| v.guest_cid)
            .and_then(|v| v.guest_ip.clone())
    }

    pub async fn exec(&self, vm_id: &str, cmd: &str) -> Result<GuestExecResponse> {
        self.exec_with_options(
            vm_id,
            &GuestExecRequest {
                cmd: cmd.to_string(),
                workdir: None,
                exec_id: None,
                timeout_secs: None,
                detach: false,
            },
        )
        .await
    }

    pub async fn exec_with_options(&self, vm_id: &str, req: &GuestExecRequest) -> Result<GuestExecResponse> {
        let client = self
            .client_for(vm_id)
            .await
            .with_context(|| format!("vm {vm_id} is not running in FirecrackerManager"))?;
        client.exec(req).await
    }

    pub async fn cancel_exec(&self, vm_id: &str, exec_id: &str) -> Result<bool> {
        let client = self
            .client_for(vm_id)
            .await
            .with_context(|| format!("vm {vm_id} is not running in FirecrackerManager"))?;
        client.cancel_exec(exec_id).await
    }

    pub async fn inject_secret(&self, vm_id: &str, name: &str, value: &str) -> Result<()> {
        let client = self
            .client_for(vm_id)
            .await
            .with_context(|| format!("vm {vm_id} is not running in FirecrackerManager"))?;
        client.inject_secret(name, value).await
    }

    pub async fn stop_vm(&self, vm_id: &str) {
        let maybe_vm = {
            let mut guard = self.vms.lock().await;
            guard.remove(vm_id)
        };
        if let Some(mut vm) = maybe_vm {
            let slot = vm.net_slot;
            let tap = vm.tap_name.clone();
            vm.stop_keep_tap().await;
            if let Some(ref t) = tap {
                self.release_tap(t).await;
            }
            self.free_slot(slot).await;
            let mut pin = self.pinned_ssh_vm.lock().await;
            if pin.as_deref() == Some(vm_id) {
                *pin = None;
            }
        }
    }

    pub fn mem_snapshot_path(&self, vm_id: &str) -> PathBuf {
        self.paths.mem_snapshot_dir.join(vm_id)
    }

    pub async fn mem_snapshot_exists(&self, vm_id: &str) -> bool {
        let dir = self.mem_snapshot_path(vm_id);
        dir.join("meta.json").exists() && dir.join("vmstate").exists() && dir.join("mem.bin.zst").exists()
    }

    pub async fn mem_snapshot_total_bytes(&self) -> u64 {
        let root = &self.paths.mem_snapshot_dir;
        let mut total = 0u64;
        let Ok(mut rd) = tokio::fs::read_dir(root).await else {
            return 0;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            if let Ok(mut sub) = tokio::fs::read_dir(entry.path()).await {
                while let Ok(Some(f)) = sub.next_entry().await {
                    if let Ok(m) = f.metadata().await {
                        total = total.saturating_add(m.len());
                    }
                }
            }
        }
        total
    }

    pub async fn delete_memory_snapshot(&self, vm_id: &str) {
        let _ = tokio::fs::remove_dir_all(self.mem_snapshot_path(vm_id)).await;
    }

    /// **Same-VM-only** memory snapshot (`Paused` tier per ADR-003):
    /// pauses Firecracker via `api.sock`, dumps `vmstate` + `mem.bin`,
    /// compresses `mem.bin` with `zstd -1 -T2 --rm`, persists `meta.json`,
    /// then stops the process and releases runtime resources.
    /// Note: callers MUST never clone this snapshot to a different VM.
    pub async fn snapshot_and_stop(&self, vm_id: &str) -> Result<u64> {
        let snap_dir = self.mem_snapshot_path(vm_id);
        let _ = tokio::fs::remove_dir_all(&snap_dir).await;
        tokio::fs::create_dir_all(&snap_dir).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.paths.mem_snapshot_dir, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(&snap_dir, std::fs::Permissions::from_mode(0o700));
        }

        let (api_sock, meta) = {
            let guard = self.vms.lock().await;
            let vm = guard
                .get(vm_id)
                .with_context(|| format!("vm {vm_id} not running for memory snapshot"))?;
            let meta = MemSnapshotMeta {
                vm_id: vm.vm_id.clone(),
                guest_cid: vm.guest_cid,
                net_slot: vm.net_slot,
                tap_name: vm.tap_name.clone(),
                guest_ip: vm.guest_ip.clone(),
                vm_dir: vm.vm_dir.clone(),
                created_at_unix: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0),
            };
            (vm.api_sock.clone(), meta)
        };

        let api = crate::fc_api::FirecrackerApiClient::new(&api_sock);
        api.pause().await?;
        let vmstate = snap_dir.join("vmstate");
        let mem_bin = snap_dir.join("mem.bin");
        if let Err(e) = api.create_snapshot(&vmstate, &mem_bin).await {
            let _ = api.resume().await;
            let _ = tokio::fs::remove_dir_all(&snap_dir).await;
            return Err(e);
        }

        // Compress mem.bin with zstd (--rm removes uncompressed mem.bin on success).
        let zstd_out = Command::new("zstd")
            .args(["-1", "-T2", "-f", "--rm", &mem_bin.to_string_lossy()])
            .output()
            .await
            .context("failed to invoke zstd for memory snapshot")?;
        if !zstd_out.status.success() {
            let _ = api.resume().await;
            let _ = tokio::fs::remove_dir_all(&snap_dir).await;
            bail!("zstd failed: {}", String::from_utf8_lossy(&zstd_out.stderr).trim());
        }

        let meta_bytes = serde_json::to_vec_pretty(&meta)?;
        tokio::fs::write(snap_dir.join("meta.json"), meta_bytes).await?;

        let snap_bytes = tokio::fs::metadata(snap_dir.join("mem.bin.zst"))
            .await
            .map(|m| m.len())
            .unwrap_or(0)
            + tokio::fs::metadata(&vmstate).await.map(|m| m.len()).unwrap_or(0);

        // Tear down running child process and delete its tap so no other VM can reuse
        // the exact `host_dev_name` recorded inside the Firecracker snapshot metadata.
        let maybe_vm = {
            let mut guard = self.vms.lock().await;
            guard.remove(vm_id)
        };
        if let Some(mut vm) = maybe_vm {
            let slot = vm.net_slot;
            vm.stop().await;
            self.free_slot(slot).await;
        }
        Ok(snap_bytes)
    }

    /// Restores a VM from its **same-VM-only** compressed memory snapshot (`PUT /snapshot/load`).
    /// Re-creates the exact original `tap` name required by Firecracker snapshot metadata.
    pub async fn restore_from_memory_snapshot(&self, vm_id: &str) -> Result<GuestVsockClient> {
        let snap_dir = self.mem_snapshot_path(vm_id);
        let meta_raw = tokio::fs::read_to_string(snap_dir.join("meta.json"))
            .await
            .with_context(|| format!("missing memory snapshot meta.json for {vm_id}"))?;
        let meta: MemSnapshotMeta = serde_json::from_str(&meta_raw)?;
        let vmstate = snap_dir.join("vmstate");
        let mem_zst = snap_dir.join("mem.bin.zst");
        let mem_bin = snap_dir.join("mem.bin");

        // Decompress mem.bin.zst -> mem.bin.
        let zstd_out = Command::new("zstd")
            .args(["-d", "-f", &mem_zst.to_string_lossy(), "-o", &mem_bin.to_string_lossy()])
            .output()
            .await
            .context("failed to decompress mem.bin.zst")?;
        if !zstd_out.status.success() {
            bail!("zstd -d failed: {}", String::from_utf8_lossy(&zstd_out.stderr).trim());
        }

        // Recreate exact original tap interface (removing it from idle pool if it was pooled).
        if let (Some(ref bridge), Some(ref tap)) = (&self.paths.l2_bridge, &meta.tap_name) {
            {
                let mut pool = self.tap_pool.lock().await;
                pool.retain(|t| t != tap);
            }
            setup_tap(bridge, tap).await?;
        }
        if let Some(slot) = meta.net_slot {
            self.used_slots.lock().await.insert(slot);
        }

        let _ = tokio::fs::remove_dir_all(&meta.vm_dir).await;
        tokio::fs::create_dir_all(&meta.vm_dir).await?;
        let api_sock = meta.vm_dir.join("api.sock");
        let vsock_uds = meta.vm_dir.join("vsock.sock");
        let console_path = meta.vm_dir.join("console.log");
        let log_file = std::fs::File::create(&console_path)?;
        let log_err = log_file.try_clone()?;

        let mut child = Command::new(&self.paths.firecracker_bin)
            .args(["--api-sock"])
            .arg(&api_sock)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .kill_on_drop(true)
            .spawn()
            .context("failed to spawn firecracker for snapshot restore")?;

        let api_wait = Instant::now();
        while !api_sock.exists() {
            if api_wait.elapsed() > Duration::from_secs(5) {
                let _ = child.kill().await;
                bail!("timed out waiting for firecracker api.sock on restore of {vm_id}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let api = crate::fc_api::FirecrackerApiClient::new(&api_sock);
        if let Err(e) = api.load_snapshot(&vmstate, &mem_bin).await {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = tokio::fs::remove_file(&mem_bin).await;
            if let Some(ref tap) = meta.tap_name {
                let _ = cleanup_tap(tap).await;
            }
            self.free_slot(meta.net_slot).await;
            return Err(e);
        }

        let client = GuestVsockClient::new(&vsock_uds);
        let ready_start = Instant::now();
        while ready_start.elapsed() < Duration::from_secs(5) {
            if client.health().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Snapshot successfully restored — drop snapshot artifacts to keep disk bounded.
        let _ = tokio::fs::remove_dir_all(&snap_dir).await;

        let mut guard = self.vms.lock().await;
        guard.insert(
            vm_id.to_string(),
            RunningVm {
                vm_id: vm_id.to_string(),
                guest_cid: meta.guest_cid,
                net_slot: meta.net_slot,
                tap_name: meta.tap_name,
                guest_ip: meta.guest_ip,
                vm_dir: meta.vm_dir,
                api_sock,
                vsock_uds,
                client: client.clone(),
                child,
            },
        );
        Ok(client)
    }

    pub async fn api_client_for(&self, vm_id: &str) -> Option<crate::fc_api::FirecrackerApiClient> {
        let guard = self.vms.lock().await;
        guard
            .get(vm_id)
            .map(|v| crate::fc_api::FirecrackerApiClient::new(&v.api_sock))
    }

    pub fn mem_snapshot_dir_bytes(&self, vm_id: &str) -> u64 {
        crate::storage::dir_size_bytes(&self.mem_snapshot_path(vm_id))
    }

    pub async fn active_count(&self) -> usize {
        self.vms.lock().await.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_and_lists_images_with_symlinks_and_rejects_traversal() {
        let base = std::env::temp_dir().join(format!("boxd-rt-images-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let img_dir = base.join("images");
        let backing_dir = base.join("storage");
        std::fs::create_dir_all(&img_dir).unwrap();
        std::fs::create_dir_all(&backing_dir).unwrap();

        let default_img = img_dir.join("dev-full-v1.ext4");
        std::fs::write(&default_img, vec![0u8; 4096]).unwrap();

        let android_backing = backing_dir.join("android-build-v1.ext4");
        std::fs::write(&android_backing, vec![1u8; 8192]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&android_backing, img_dir.join("android-build-v1.ext4")).unwrap();
        #[cfg(not(unix))]
        std::fs::write(img_dir.join("android-build-v1.ext4"), vec![1u8; 8192]).unwrap();

        let mut paths = FirecrackerPaths::default();
        paths.rootfs_ext4 = default_img.clone();
        paths.images_dir = img_dir.clone();
        let mgr = FirecrackerManager::new(paths);

        assert_eq!(mgr.resolve_rootfs_path(None).unwrap(), default_img);
        assert_eq!(mgr.resolve_rootfs_path(Some("")).unwrap(), default_img);
        assert_eq!(mgr.resolve_rootfs_path(Some("default")).unwrap(), default_img);
        assert_eq!(
            mgr.resolve_rootfs_path(Some("android-build-v1")).unwrap(),
            img_dir.join("android-build-v1.ext4")
        );
        assert_eq!(
            mgr.resolve_rootfs_path(Some("android-build-v1.ext4")).unwrap(),
            img_dir.join("android-build-v1.ext4")
        );

        assert!(mgr.resolve_rootfs_path(Some("../etc/passwd")).is_err());
        assert!(mgr.resolve_rootfs_path(Some("a/b")).is_err());
        assert!(mgr.resolve_rootfs_path(Some("a\\b")).is_err());
        assert!(mgr.resolve_rootfs_path(Some(".hidden")).is_err());
        assert!(mgr.resolve_rootfs_path(Some("missing-image")).is_err());

        let listed = mgr.list_images();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "android-build-v1");
        assert!(!listed[0].is_default);
        assert_eq!(listed[0].apparent_bytes, 8192);
        assert_eq!(listed[1].name, "dev-full-v1");
        assert!(listed[1].is_default);

        let _ = std::fs::remove_dir_all(&base);
    }
}
