//! SSH Username-Routing Gateway (Bastion) built into `boxd-server` using `russh 0.65`.
//!
//! Allows multiple users/agents to connect concurrently to their own L2 MicroVMs over a
//! single loopback listener (`127.0.0.1:2222`) / single Nexus service (`boxd-l1/boxd-ssh`):
//!
//! - `ssh -p 2222 vm-cf723f1004@127.0.0.1`      -> VM `vm-cf723f1004` as `root`
//! - `ssh -p 2222 dev-01@127.0.0.1`             -> VM named `dev-01` as `root`
//! - `ssh -p 2222 root+vm-cf723f1004@127.0.0.1` -> VM `vm-cf723f1004` as `root`
//! - `ssh -p 2222 root@127.0.0.1`               -> pinned VM (or latest running VM)
//!
//! Also supports transparent auto-resume of `paused`/`stopped` target VMs on connect,
//! interactive PTY shell, `exec`, `sftp` (OpenSSH 9+ `scp`), window resize, and exit codes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use boxd_api::{AppState, ensure_vm_running_by_id};
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg, PublicKey, load_secret_key};
use russh::server::{Auth, ChannelOpenHandle, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, ChannelMsg, Pty};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
pub struct SshGatewayConfig {
    pub listen_addr: SocketAddr,
    pub host_key_path: PathBuf,
    pub guest_key_path: PathBuf,
    pub authorized_keys_path: PathBuf,
    pub fallback_target: Option<String>,
}

/// Parses SSH username routing syntax safely.
/// Returns `(Option<vm_id_or_name>, guest_user)`.
pub fn parse_ssh_route_user(raw_user: &str) -> Option<(Option<String>, String)> {
    let u = raw_user.trim();
    if u.is_empty() || u.len() > 128 {
        return None;
    }
    if !u
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
    {
        return None;
    }
    if u == "root" {
        return Some((None, "root".to_string()));
    }
    if let Some((guest_user, vm_ref)) = u.split_once('+') {
        if guest_user.is_empty() || vm_ref.is_empty() || vm_ref.contains('+') {
            return None;
        }
        return Some((Some(vm_ref.to_string()), guest_user.to_string()));
    }
    Some((Some(u.to_string()), "root".to_string()))
}

fn load_or_generate_ed25519(path: &Path, label: &str) -> Result<PrivateKey> {
    if path.is_file() {
        let key = load_secret_key(path, None)
            .with_context(|| format!("failed to load {label} key at {}", path.display()))?;
        return Ok(key);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut seed = [0u8; 32];
    let mut f = std::fs::File::open("/dev/urandom")?;
    std::io::Read::read_exact(&mut f, &mut seed)?;
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
    let openssh = key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .context("failed to encode generated ed25519 key")?;
    std::fs::write(path, openssh.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    // Write companion `.pub` file so operators/scripts can inject the guest client key easily.
    let pub_path = path.with_extension("pub");
    let pub_line = format!(
        "{}\n",
        key.public_key()
            .to_openssh()
            .context("failed to encode public key")?
    );
    let _ = std::fs::write(&pub_path, pub_line);
    tracing::info!(%label, path = %path.display(), "generated new ed25519 SSH key");
    Ok(key)
}

fn is_authorized_pubkey(authorized_keys_path: &Path, client_key: &PublicKey) -> bool {
    let Ok(content) = std::fs::read_to_string(authorized_keys_path) else {
        tracing::warn!(path = %authorized_keys_path.display(), "authorized_keys unreadable");
        return false;
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Ok(pk) = PublicKey::from_openssh(trimmed) {
            if pk.key_data() == client_key.key_data() {
                return true;
            }
        }
    }
    false
}

pub async fn run_ssh_gateway(cfg: SshGatewayConfig, state: AppState) -> Result<()> {
    let host_key = load_or_generate_ed25519(&cfg.host_key_path, "ssh-gateway-host")?;
    let guest_key = Arc::new(load_or_generate_ed25519(&cfg.guest_key_path, "ssh-gateway-guest")?);

    let server_cfg = Arc::new(russh::server::Config {
        keys: vec![host_key],
        auth_rejection_time: Duration::from_millis(200),
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: Some(Duration::from_secs(3600)),
        ..Default::default()
    });

    let listener = TcpListener::bind(cfg.listen_addr).await?;
    tracing::info!(
        listen = %cfg.listen_addr,
        auth_keys = %cfg.authorized_keys_path.display(),
        guest_key = %cfg.guest_key_path.display(),
        "boxd-ssh username-routing gateway listening (supports <vm_id>@host, <name>@host, root+<vm>@host, root@host)"
    );

    loop {
        let (stream, peer) = listener.accept().await?;
        let scfg = server_cfg.clone();
        let handler = GatewayHandler {
            peer,
            state: state.clone(),
            guest_key: guest_key.clone(),
            authorized_keys_path: cfg.authorized_keys_path.clone(),
            fallback_target: cfg.fallback_target.clone(),
            target_vm_id: None,
            target_addr: None,
            guest_user: "root".to_string(),
            client_channels: HashMap::new(),
            ptys: HashMap::new(),
            envs: HashMap::new(),
        };
        tokio::spawn(async move {
            match russh::server::run_stream(scfg, stream, handler).await {
                Ok(session) => {
                    if let Err(e) = session.await {
                        tracing::debug!(%peer, error = %e, "ssh gateway session closed");
                    }
                }
                Err(e) => tracing::debug!(%peer, error = %e, "ssh gateway handshake failed"),
            }
        });
    }
}

#[derive(Clone)]
struct PtySpec {
    term: String,
    col_width: u32,
    row_height: u32,
    pix_width: u32,
    pix_height: u32,
    modes: Vec<(Pty, u32)>,
}

enum BackendAction {
    Shell,
    Exec(String),
    Subsystem(String),
}

struct BackendClientHandler;

impl russh::client::Handler for BackendClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Internal L2 bridge only (172.16.0.x); guest rootfs is ephemeral & recreated per image.
        Ok(true)
    }
}

struct GatewayHandler {
    peer: SocketAddr,
    state: AppState,
    guest_key: Arc<PrivateKey>,
    authorized_keys_path: PathBuf,
    fallback_target: Option<String>,
    target_vm_id: Option<String>,
    target_addr: Option<String>,
    guest_user: String,
    client_channels: HashMap<ChannelId, Channel<Msg>>,
    ptys: HashMap<ChannelId, PtySpec>,
    envs: HashMap<ChannelId, Vec<(String, String)>>,
}

impl GatewayHandler {
    async fn resolve_target(&mut self, raw_user: &str) -> Result<(), String> {
        let (vm_ref_opt, guest_user) = parse_ssh_route_user(raw_user)
            .ok_or_else(|| format!("invalid ssh username format: {raw_user}"))?;
        self.guest_user = guest_user;

        if let Some(vm_ref) = vm_ref_opt {
            let (vm, guest_ip) = ensure_vm_running_by_id(&self.state, &vm_ref)
                .await
                .map_err(|(_, body)| body.to_string())?;
            let ip = guest_ip.ok_or_else(|| format!("vm {} has no L2 guest IP", vm.id))?;
            self.target_vm_id = Some(vm.id);
            self.target_addr = Some(format!("{ip}:22"));
            return Ok(());
        }

        // Legacy `root@host`: prefer pinned VM, else latest running VM, else static fallback.
        if let Some(ref rt) = self.state.runtime {
            if let Some(pinned) = rt.pinned_ssh_vm().await {
                if let Ok((vm, Some(ip))) = ensure_vm_running_by_id(&self.state, &pinned).await {
                    self.target_vm_id = Some(vm.id);
                    self.target_addr = Some(format!("{ip}:22"));
                    return Ok(());
                }
            }
            if let Some(ip) = rt.latest_guest_ip().await {
                self.target_vm_id = None;
                self.target_addr = Some(format!("{ip}:22"));
                return Ok(());
            }
        }
        if let Some(ref fb) = self.fallback_target {
            self.target_vm_id = None;
            self.target_addr = Some(fb.clone());
            return Ok(());
        }
        Err("no running L2 VM available for legacy root login".to_string())
    }

    fn spawn_bridge(
        &mut self,
        id: ChannelId,
        session: &mut Session,
        action: BackendAction,
    ) -> Result<(), russh::Error> {
        let Some(client_ch) = self.client_channels.remove(&id) else {
            return session.channel_failure(id);
        };
        let Some(target_addr) = self.target_addr.clone() else {
            return session.channel_failure(id);
        };
        session.channel_success(id)?;

        let pty = self.ptys.remove(&id);
        let envs = self.envs.remove(&id).unwrap_or_default();
        let guest_user = self.guest_user.clone();
        let guest_key = self.guest_key.clone();
        let vm_id = self.target_vm_id.clone();
        let peer = self.peer;

        tokio::spawn(async move {
            if let Err(e) = bridge_channel(
                client_ch,
                &target_addr,
                &guest_user,
                guest_key,
                pty,
                envs,
                action,
            )
            .await
            {
                tracing::warn!(%peer, ?vm_id, %target_addr, error = %e, "ssh bridge failed");
            }
        });
        Ok(())
    }
}

impl russh::server::Handler for GatewayHandler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if !is_authorized_pubkey(&self.authorized_keys_path, &key.public_key) {
            tracing::warn!(peer = %self.peer, %user, "ssh gateway rejected unauthorized key");
            return Ok(Auth::reject());
        }
        match self.resolve_target(user).await {
            Ok(()) => {
                tracing::info!(
                    peer = %self.peer,
                    %user,
                    vm_id = ?self.target_vm_id,
                    target = ?self.target_addr,
                    "ssh gateway session authorized"
                );
                Ok(Auth::Accept)
            }
            Err(reason) => {
                tracing::warn!(peer = %self.peer, %user, %reason, "ssh gateway target resolution failed");
                Ok(Auth::reject())
            }
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.client_channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        pix_width: u32,
        pix_height: u32,
        modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.ptys.insert(
            channel,
            PtySpec {
                term: term.to_string(),
                col_width,
                row_height,
                pix_width,
                pix_height,
                modes: modes.to_vec(),
            },
        );
        session.channel_success(channel)
    }

    async fn env_request(
        &mut self,
        channel: ChannelId,
        variable_name: &str,
        variable_value: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.envs
            .entry(channel)
            .or_default()
            .push((variable_name.to_string(), variable_value.to_string()));
        session.channel_success(channel)
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.spawn_bridge(channel, session, BackendAction::Shell)
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        self.spawn_bridge(channel, session, BackendAction::Exec(cmd))
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.spawn_bridge(channel, session, BackendAction::Subsystem(name.to_string()))
    }
}

async fn bridge_channel(
    mut client_ch: Channel<Msg>,
    target_addr: &str,
    guest_user: &str,
    guest_key: Arc<PrivateKey>,
    pty: Option<PtySpec>,
    envs: Vec<(String, String)>,
    action: BackendAction,
) -> Result<()> {
    let backend_cfg = Arc::new(russh::client::Config {
        inactivity_timeout: Some(Duration::from_secs(3600)),
        ..Default::default()
    });
    let mut handle = tokio::time::timeout(
        Duration::from_secs(10),
        russh::client::connect(backend_cfg, target_addr, BackendClientHandler),
    )
    .await
    .context("backend guest SSH connect timeout")??;

    let auth_res = handle
        .authenticate_publickey(
            guest_user,
            PrivateKeyWithHashAlg::new(guest_key, None),
        )
        .await?;
    if !auth_res.success() {
        bail!("backend guest SSH auth rejected for {guest_user}@{target_addr}");
    }

    let mut backend_ch = handle.channel_open_session().await?;

    if let Some(p) = pty {
        let _ = backend_ch
            .request_pty(
                true,
                &p.term,
                p.col_width,
                p.row_height,
                p.pix_width,
                p.pix_height,
                &p.modes,
            )
            .await;
    }
    for (k, v) in envs {
        let _ = backend_ch.set_env(false, k, v).await;
    }
    match action {
        BackendAction::Shell => backend_ch.request_shell(true).await?,
        BackendAction::Exec(cmd) => backend_ch.exec(true, cmd.as_bytes()).await?,
        BackendAction::Subsystem(sub) => backend_ch.request_subsystem(true, sub).await?,
    }

    loop {
        tokio::select! {
            cmsg = client_ch.wait() => {
                match cmsg {
                    Some(ChannelMsg::Data { data }) => {
                        if backend_ch.data(&data[..]).await.is_err() {
                            break;
                        }
                    }
                    Some(ChannelMsg::WindowChange { col_width, row_height, pix_width, pix_height }) => {
                        let _ = backend_ch.window_change(col_width, row_height, pix_width, pix_height).await;
                    }
                    Some(ChannelMsg::Eof) => {
                        let _ = backend_ch.eof().await;
                    }
                    Some(ChannelMsg::Close) | None => {
                        let _ = backend_ch.close().await;
                        break;
                    }
                    _ => {}
                }
            }
            bmsg = backend_ch.wait() => {
                match bmsg {
                    Some(ChannelMsg::Data { data }) => {
                        if client_ch.data(&data[..]).await.is_err() {
                            break;
                        }
                    }
                    Some(ChannelMsg::ExtendedData { data, ext }) => {
                        if client_ch.extended_data(ext, &data[..]).await.is_err() {
                            break;
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        let _ = client_ch.exit_status(exit_status).await;
                    }
                    Some(ChannelMsg::Eof) => {
                        let _ = client_ch.eof().await;
                    }
                    Some(ChannelMsg::Close) | None => {
                        let _ = client_ch.close().await;
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    let _ = handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_rejects_invalid_ssh_users() {
        assert_eq!(
            parse_ssh_route_user("root"),
            Some((None, "root".to_string()))
        );
        assert_eq!(
            parse_ssh_route_user("vm-cf723f1004"),
            Some((Some("vm-cf723f1004".to_string()), "root".to_string()))
        );
        assert_eq!(
            parse_ssh_route_user("dev-01"),
            Some((Some("dev-01".to_string()), "root".to_string()))
        );
        assert_eq!(
            parse_ssh_route_user("root+vm-abc123"),
            Some((Some("vm-abc123".to_string()), "root".to_string()))
        );
        assert_eq!(parse_ssh_route_user(""), None);
        assert_eq!(parse_ssh_route_user("vm;id"), None);
        assert_eq!(parse_ssh_route_user("a/b"), None);
        assert_eq!(parse_ssh_route_user("root+"), None);
        assert_eq!(parse_ssh_route_user("a+b+c"), None);
    }
}
