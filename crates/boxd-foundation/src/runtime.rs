//! Firecracker MicroVM lifecycle manager (`start`, `wait_ready`, `exec`, `with_fsfreeze`, `stop`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::firecracker::{FirecrackerVmConfig, NetworkInterface};
use crate::guest_client::{GuestExecRequest, GuestExecResponse, GuestVsockClient};
use crate::net::{guest_ip_for_slot, guest_mac_for_slot, tap_name_for_vm};
use crate::vsock::VsockError;

const READY_TIMEOUT: Duration = Duration::from_secs(15);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct FirecrackerPaths {
    pub firecracker_bin: PathBuf,
    pub kernel_path: PathBuf,
    pub rootfs_ext4: PathBuf,
    pub runtime_dir: PathBuf,
    /// Optional L1 bridge (e.g. `br-boxd-l2`). When set, each VM receives a dedicated
    /// `tap` device attached to this bridge and a deterministic `172.16.0.x/24` IPv4 address.
    pub l2_bridge: Option<String>,
    pub l2_gateway_ip: String,
}

impl Default for FirecrackerPaths {
    fn default() -> Self {
        Self {
            firecracker_bin: PathBuf::from("/usr/local/bin/firecracker"),
            kernel_path: PathBuf::from("/var/lib/boxd/kernels/vmlinux-fc-x86_64"),
            rootfs_ext4: PathBuf::from("/var/lib/boxd/images/boxd-guest-rootfs.ext4"),
            runtime_dir: PathBuf::from("/run/boxd/vms"),
            l2_bridge: None,
            l2_gateway_ip: "172.16.0.1".to_string(),
        }
    }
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
}

impl FirecrackerManager {
    pub fn new(paths: FirecrackerPaths) -> Self {
        Self {
            paths,
            vms: Arc::new(Mutex::new(HashMap::new())),
            next_cid: Arc::new(Mutex::new(1001)),
            used_slots: Arc::new(Mutex::new(HashSet::new())),
        }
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
            let tap = tap_name_for_vm(vm_id)?;
            let mac = guest_mac_for_slot(slot)?;
            let ip = guest_ip_for_slot(slot)?;
            if let Err(e) = setup_tap(bridge, &tap).await {
                self.free_slot(Some(slot)).await;
                return Err(e);
            }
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

        let mut cfg = match FirecrackerVmConfig::dual_disk(
            &self.paths.kernel_path,
            &self.paths.rootfs_ext4,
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

    /// Returns the guest IP of the most recently active running VM (used by dynamic `boxd-ssh`).
    pub async fn latest_guest_ip(&self) -> Option<String> {
        let guard = self.vms.lock().await;
        guard
            .values()
            .max_by_key(|v| v.guest_cid)
            .and_then(|v| v.guest_ip.clone())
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
            let slot = vm.net_slot;
            vm.stop().await;
            self.free_slot(slot).await;
        }
    }

    pub async fn api_client_for(&self, vm_id: &str) -> Option<crate::fc_api::FirecrackerApiClient> {
        let guard = self.vms.lock().await;
        guard
            .get(vm_id)
            .map(|v| crate::fc_api::FirecrackerApiClient::new(&v.api_sock))
    }

    pub async fn active_count(&self) -> usize {
        self.vms.lock().await.len()
    }
}
