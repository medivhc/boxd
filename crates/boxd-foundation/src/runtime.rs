//! Firecracker MicroVM lifecycle manager (`start`, `wait_ready`, `exec`, `with_fsfreeze`, `stop`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::firecracker::FirecrackerVmConfig;
use crate::guest_client::{GuestExecRequest, GuestExecResponse, GuestVsockClient};
use crate::vsock::VsockError;

const READY_TIMEOUT: Duration = Duration::from_secs(15);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct FirecrackerPaths {
    pub firecracker_bin: PathBuf,
    pub kernel_path: PathBuf,
    pub rootfs_ext4: PathBuf,
    pub runtime_dir: PathBuf,
}

impl Default for FirecrackerPaths {
    fn default() -> Self {
        Self {
            firecracker_bin: PathBuf::from("/usr/local/bin/firecracker"),
            kernel_path: PathBuf::from("/var/lib/boxd/kernels/vmlinux-fc-x86_64"),
            rootfs_ext4: PathBuf::from("/var/lib/boxd/images/boxd-guest-rootfs.ext4"),
            runtime_dir: PathBuf::from("/run/boxd/vms"),
        }
    }
}

pub struct RunningVm {
    pub vm_id: String,
    pub guest_cid: u32,
    pub vm_dir: PathBuf,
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
        let _ = tokio::fs::remove_dir_all(&self.vm_dir).await;
    }
}

/// Manages active Firecracker child processes and vsock clients inside L1.
#[derive(Clone)]
pub struct FirecrackerManager {
    paths: FirecrackerPaths,
    vms: Arc<Mutex<HashMap<String, RunningVm>>>,
    next_cid: Arc<Mutex<u32>>,
}

impl FirecrackerManager {
    pub fn new(paths: FirecrackerPaths) -> Self {
        Self {
            paths,
            vms: Arc::new(Mutex::new(HashMap::new())),
            next_cid: Arc::new(Mutex::new(1001)),
        }
    }

    pub async fn start_vm(
        &self,
        vm_id: &str,
        data_disk: &Path,
        vcpus: u32,
        mem_mib: u32,
    ) -> Result<GuestVsockClient> {
        let vm_dir = self.paths.runtime_dir.join(vm_id);
        let _ = tokio::fs::remove_dir_all(&vm_dir).await;
        tokio::fs::create_dir_all(&vm_dir).await?;

        let vsock_uds = vm_dir.join("vsock.sock");
        let cfg_path = vm_dir.join("config.json");
        let console_path = vm_dir.join("console.log");

        let cid = {
            let mut guard = self.next_cid.lock().await;
            let c = *guard;
            *guard = guard.saturating_add(1);
            c
        };

        let mut cfg = FirecrackerVmConfig::dual_disk(
            &self.paths.kernel_path,
            &self.paths.rootfs_ext4,
            data_disk,
            &vsock_uds,
            cid,
            vcpus,
            mem_mib,
            None,
        )?;
        cfg.boot_source.boot_args =
            "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda ro init=/sbin/boxd-init".to_string();

        let cfg_bytes = serde_json::to_vec_pretty(&cfg)?;
        tokio::fs::write(&cfg_path, cfg_bytes).await?;

        let log_file = std::fs::File::create(&console_path)?;
        let log_err = log_file.try_clone()?;

        let mut child = Command::new(&self.paths.firecracker_bin)
            .args(["--no-api", "--config-file"])
            .arg(&cfg_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed to spawn {}", self.paths.firecracker_bin.display()))?;

        let client = GuestVsockClient::new(&vsock_uds);
        let start = Instant::now();
        let mut last_err = String::new();
        let mut ready = false;
        while start.elapsed() < READY_TIMEOUT {
            if let Ok(Some(status)) = child.try_wait() {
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
            bail!(
                "timed out waiting for boxd-guest vsock health on {vm_id} after {READY_TIMEOUT:?} (last_err={last_err})"
            );
        }

        let mut guard = self.vms.lock().await;
        if let Some(mut old) = guard.remove(vm_id) {
            old.stop().await;
        }
        guard.insert(
            vm_id.to_string(),
            RunningVm {
                vm_id: vm_id.to_string(),
                guest_cid: cid,
                vm_dir,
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

    pub async fn exec(&self, vm_id: &str, cmd: &str) -> Result<GuestExecResponse> {
        let client = self
            .client_for(vm_id)
            .await
            .with_context(|| format!("vm {vm_id} is not running in FirecrackerManager"))?;
        client
            .exec(&GuestExecRequest {
                cmd: cmd.to_string(),
                workdir: None,
            })
            .await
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
            vm.stop().await;
        }
    }

    pub async fn active_count(&self) -> usize {
        self.vms.lock().await.len()
    }
}
