//! Standalone `boxd` CLI — unifies API calls, SSH username-routing, and self-healing Nexus tunnel supervision.
//! Zero extra crate dependencies beyond the existing workspace (`anyhow`, `serde_json`, `tokio`).

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;

const USAGE: &str = r#"boxd — CLI for the private Firecracker MicroVM sandbox platform

Env:
  BOXD_API_URL     Control-plane URL (default: http://127.0.0.1:7420)
  BOXD_API_TOKEN   Bearer token (or fallback ~/.config/boxd/token)
  BOXD_OWNER       Default X-Boxd-Owner header for multi-session guardrails

Commands:
  health                                         Check control-plane health
  stats                                          Show host, memory, queue & pool stats
  ls [--owner O] [--label K=V]                   List VMs
  create [--project P] [--name N] [--owner O] [--mem M] [--vcpus V] [--repo URL] [--ref REF]
  get <vm>                                       Get VM details
  exec <vm> <cmd> [--async] [--build] [--detach-on-timeout] [--timeout S] [--idem K]
  logs <task_id> [--offset N] [--limit N] [--stream stdout|stderr] [--follow]
  events <vm> [--limit N]                        Show persistent VM lifecycle events
  netcheck <vm>                                  Run L2 DNS/USTC/rustfs/GitHub diagnostics
  ssh <vm> [--port 2222] [-- <remote_cmd>...]    SSH via username-routing gateway
  delete <vm> --yes                              Destroy VM with confirmation
  token ls | create --label L [--owner O] [--project P] [--ttl S] | revoke <id>
  counter next <project> <name> [--prefix P] [--min N]
  template ls | warmup <repo> [ref]
  connect [--device boxd-l1] [--api-port 7420] [--ssh-port 2222] [--no-ssh]
"#;

#[derive(Clone)]
struct Client {
    host_port: String,
    token: String,
    owner: Option<String>,
}

impl Client {
    fn from_env() -> Result<Self> {
        let raw_url = std::env::var("BOXD_API_URL").unwrap_or_else(|_| "http://127.0.0.1:7420".into());
        let stripped = raw_url
            .strip_prefix("http://")
            .unwrap_or(&raw_url)
            .trim_end_matches('/')
            .to_string();
        if stripped.starts_with("https://") {
            bail!("boxd-cli lightweight client supports plain HTTP (use loopback / nexus connect tunnel)");
        }
        let token = std::env::var("BOXD_API_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let home = std::env::var("HOME").ok()?;
                let s = std::fs::read_to_string(format!("{home}/.config/boxd/token")).ok()?;
                let trimmed = s.trim().to_string();
                (!trimmed.is_empty()).then_some(trimmed)
            })
            .unwrap_or_default();
        let owner = std::env::var("BOXD_OWNER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Ok(Self {
            host_port: stripped,
            token,
            owner,
        })
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        extra_headers: &[(&str, &str)],
    ) -> Result<(u16, String)> {
        let mut stream = tokio::time::timeout(
            Duration::from_secs(10),
            TcpStream::connect(&self.host_port),
        )
        .await
        .with_context(|| format!("connect timeout to {}", self.host_port))?
        .with_context(|| format!("failed to connect to {}", self.host_port))?;

        let body_str = body.map(|b| b.to_string()).unwrap_or_default();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n", self.host_port);
        if !self.token.is_empty() {
            req.push_str(&format!("Authorization: Bearer {}\r\n", self.token));
        }
        if let Some(ref o) = self.owner {
            req.push_str(&format!("X-Boxd-Owner: {o}\r\n"));
        }
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body_str}", body_str.len()));

        stream.write_all(req.as_bytes()).await?;
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await?;
        let raw = String::from_utf8_lossy(&resp);
        let (head, raw_body) = raw
            .split_once("\r\n\r\n")
            .context("malformed HTTP response")?;
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .context("missing HTTP status code")?;
        let decoded = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
            decode_chunked(raw_body)
        } else {
            raw_body.to_string()
        };
        Ok((status, decoded))
    }
}

fn decode_chunked(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((len_line, rest)) = s.split_once("\r\n") {
        let sz = usize::from_str_radix(len_line.trim(), 16).unwrap_or(0);
        if sz == 0 || rest.len() < sz {
            break;
        }
        out.push_str(&rest[..sz]);
        s = rest[sz..].strip_prefix("\r\n").unwrap_or(&rest[sz..]);
    }
    out
}

fn parse_flags(args: &[String]) -> (Vec<String>, HashMap<String, String>) {
    let mut pos = Vec::new();
    let mut flags = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            pos.extend(args[i + 1..].iter().cloned());
            break;
        }
        if let Some(name) = a.strip_prefix("--") {
            if let Some((k, v)) = name.split_once('=') {
                flags.insert(k.to_string(), v.to_string());
            } else if matches!(
                name,
                "async" | "build" | "detach-on-timeout" | "follow" | "yes" | "no-ssh"
            ) {
                flags.insert(name.to_string(), "true".to_string());
            } else if i + 1 < args.len() {
                flags.insert(name.to_string(), args[i + 1].clone());
                i += 1;
            } else {
                flags.insert(name.to_string(), "true".to_string());
            }
        } else {
            pos.push(a.clone());
        }
        i += 1;
    }
    (pos, flags)
}

fn pretty_print(status: u16, body: &str) -> Result<()> {
    match serde_json::from_str::<Value>(body) {
        Ok(v) => println!("{}", serde_json::to_string_pretty(&v)?),
        Err(_) => println!("{body}"),
    }
    if status >= 400 {
        std::process::exit(1);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.is_empty() || raw[0] == "-h" || raw[0] == "--help" || raw[0] == "help" {
        print!("{USAGE}");
        return Ok(());
    }
    let cmd = raw[0].as_str();
    let (pos, flags) = parse_flags(&raw[1..]);

    if cmd == "connect" {
        return run_connect(&flags).await;
    }
    if cmd == "ssh" {
        return run_ssh(&pos, &flags).await;
    }

    let client = Client::from_env()?;
    match cmd {
        "health" => {
            let (s, b) = client.request("GET", "/v1/health", None, &[]).await?;
            pretty_print(s, &b)?;
        }
        "stats" => {
            let (s, b) = client.request("GET", "/v1/stats", None, &[]).await?;
            pretty_print(s, &b)?;
        }
        "ls" => {
            let mut qs = Vec::new();
            if let Some(o) = flags.get("owner") {
                qs.push(format!("owner={o}"));
            }
            if let Some(l) = flags.get("label") {
                qs.push(format!("label={l}"));
            }
            let path = if qs.is_empty() {
                "/v1/vms".to_string()
            } else {
                format!("/v1/vms?{}", qs.join("&"))
            };
            let (s, b) = client.request("GET", &path, None, &[]).await?;
            pretty_print(s, &b)?;
        }
        "get" => {
            let vm = pos.first().context("usage: boxd get <vm>")?;
            let (s, b) = client.request("GET", &format!("/v1/vms/{vm}"), None, &[]).await?;
            pretty_print(s, &b)?;
        }
        "create" => {
            let mut body = json!({
                "project_id": flags.get("project").map(String::as_str).unwrap_or("default"),
                "vcpus": flags.get("vcpus").and_then(|v| v.parse::<u32>().ok()).unwrap_or(4),
                "mem_mib": flags.get("mem").and_then(|v| v.parse::<u32>().ok()).unwrap_or(2048),
            });
            if let Some(n) = flags.get("name") {
                body["name"] = json!(n);
            }
            if let Some(o) = flags.get("owner") {
                body["owner"] = json!(o);
            }
            if let Some(r) = flags.get("repo") {
                body["repo"] = json!(r);
            }
            if let Some(rf) = flags.get("ref") {
                body["ref"] = json!(rf);
            }
            let (s, b) = client.request("POST", "/v1/vms", Some(&body), &[]).await?;
            pretty_print(s, &b)?;
        }
        "exec" => {
            if pos.len() < 2 {
                bail!("usage: boxd exec <vm> <cmd> [--async] [--build] [--detach-on-timeout] [--timeout S] [--idem K]");
            }
            let vm = &pos[0];
            let remote_cmd = pos[1..].join(" ");
            let mut body = json!({
                "cmd": remote_cmd,
                "is_build": flags.contains_key("build"),
                "async": flags.contains_key("async"),
                "detach_on_timeout": flags.contains_key("detach-on-timeout"),
            });
            if let Some(t) = flags.get("timeout").and_then(|v| v.parse::<u64>().ok()) {
                body["timeout_secs"] = json!(t);
            }
            let mut extra = Vec::new();
            if let Some(k) = flags.get("idem") {
                extra.push(("Idempotency-Key", k.as_str()));
            }
            let (s, b) = client
                .request("POST", &format!("/v1/vms/{vm}/exec"), Some(&body), &extra)
                .await?;
            pretty_print(s, &b)?;
        }
        "logs" => {
            let task_id = pos.first().context("usage: boxd logs <task_id> [--offset N] [--follow]")?;
            let mut offset: usize = flags.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
            let limit: usize = flags.get("limit").and_then(|v| v.parse().ok()).unwrap_or(65536);
            let stream = flags.get("stream").map(String::as_str).unwrap_or("stdout");
            let follow = flags.contains_key("follow");
            loop {
                let path = format!("/v1/tasks/{task_id}/log?offset={offset}&limit={limit}&stream={stream}");
                let (s, b) = client.request("GET", &path, None, &[]).await?;
                if s >= 400 {
                    pretty_print(s, &b)?;
                }
                let v: Value = serde_json::from_str(&b)?;
                if let Some(c) = v["content"].as_str() {
                    print!("{c}");
                }
                offset = v["nextOffset"].as_u64().unwrap_or(offset as u64) as usize;
                if !follow || v["eof"].as_bool().unwrap_or(false) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
        }
        "events" => {
            let vm = pos.first().context("usage: boxd events <vm> [--limit N]")?;
            let limit = flags.get("limit").map(String::as_str).unwrap_or("50");
            let (s, b) = client
                .request("GET", &format!("/v1/vms/{vm}/events?limit={limit}"), None, &[])
                .await?;
            pretty_print(s, &b)?;
        }
        "netcheck" => {
            let vm = pos.first().context("usage: boxd netcheck <vm>")?;
            let (s, b) = client.request("GET", &format!("/v1/vms/{vm}/netcheck"), None, &[]).await?;
            pretty_print(s, &b)?;
        }
        "delete" => {
            let vm = pos.first().context("usage: boxd delete <vm> --yes")?;
            if !flags.contains_key("yes") {
                bail!("refusing to delete without --yes");
            }
            let (s, b) = client
                .request("DELETE", &format!("/v1/vms/{vm}"), None, &[("X-Confirm-Delete", vm.as_str())])
                .await?;
            pretty_print(s, &b)?;
        }
        "token" => match pos.first().map(String::as_str) {
            Some("ls") => {
                let (s, b) = client.request("GET", "/v1/tokens", None, &[]).await?;
                pretty_print(s, &b)?;
            }
            Some("create") => {
                let label = flags.get("label").context("usage: boxd token create --label L [--owner O] [--project P] [--ttl S]")?;
                let mut body = json!({ "label": label });
                if let Some(o) = flags.get("owner") {
                    body["owner"] = json!(o);
                }
                if let Some(p) = flags.get("project") {
                    body["project_id"] = json!(p);
                }
                if let Some(t) = flags.get("ttl").and_then(|v| v.parse::<i64>().ok()) {
                    body["ttl_secs"] = json!(t);
                }
                let (s, b) = client.request("POST", "/v1/tokens", Some(&body), &[]).await?;
                pretty_print(s, &b)?;
            }
            Some("revoke") => {
                let id = pos.get(1).context("usage: boxd token revoke <id>")?;
                let (s, b) = client.request("DELETE", &format!("/v1/tokens/{id}"), None, &[]).await?;
                pretty_print(s, &b)?;
            }
            _ => bail!("usage: boxd token ls | create --label L | revoke <id>"),
        },
        "counter" => match (pos.first().map(String::as_str), pos.get(1), pos.get(2)) {
            (Some("next"), Some(proj), Some(name)) => {
                let mut body = json!({});
                if let Some(p) = flags.get("prefix") {
                    body["prefix"] = json!(p);
                }
                if let Some(m) = flags.get("min").and_then(|v| v.parse::<i64>().ok()) {
                    body["min_value"] = json!(m);
                }
                let (s, b) = client
                    .request(
                        "POST",
                        &format!("/v1/projects/{proj}/counters/{name}/next"),
                        Some(&body),
                        &[],
                    )
                    .await?;
                pretty_print(s, &b)?;
            }
            _ => bail!("usage: boxd counter next <project> <name> [--prefix P] [--min N]"),
        },
        "template" => match pos.first().map(String::as_str) {
            Some("ls") => {
                let (s, b) = client.request("GET", "/v1/templates", None, &[]).await?;
                pretty_print(s, &b)?;
            }
            Some("warmup") => {
                let repo = pos.get(1).context("usage: boxd template warmup <repo> [ref]")?;
                let git_ref = pos.get(2).map(String::as_str).unwrap_or("main");
                let body = json!({ "repo": repo, "ref": git_ref });
                let (s, b) = client.request("POST", "/v1/templates/warmup", Some(&body), &[]).await?;
                pretty_print(s, &b)?;
            }
            _ => bail!("usage: boxd template ls | warmup <repo> [ref]"),
        },
        other => bail!("unknown command: {other}\n\n{USAGE}"),
    }
    Ok(())
}

async fn run_ssh(pos: &[String], flags: &HashMap<String, String>) -> Result<()> {
    let vm = pos.first().context("usage: boxd ssh <vm> [--port 2222] [-- <remote_cmd>...]")?;
    let port = flags.get("port").map(String::as_str).unwrap_or("2222");
    let mut cmd = Command::new("ssh");
    cmd.args(["-p", port, &format!("{vm}@127.0.0.1")]);
    if pos.len() > 1 {
        cmd.args(&pos[1..]);
    }
    let status = cmd.status().await.context("failed to launch ssh")?;
    std::process::exit(status.code().unwrap_or(1));
}

async fn run_connect(flags: &HashMap<String, String>) -> Result<()> {
    let device = flags.get("device").map(String::as_str).unwrap_or("boxd-l1");
    let api_port = flags.get("api-port").map(String::as_str).unwrap_or("7420");
    let ssh_port = flags.get("ssh-port").map(String::as_str).unwrap_or("2222");
    let with_ssh = !flags.contains_key("no-ssh");
    let api_listen = format!("127.0.0.1:{api_port}");
    let ssh_listen = format!("127.0.0.1:{ssh_port}");

    eprintln!("[boxd connect] supervising {device}/boxd-api -> {api_listen} (ssh={with_ssh}: {ssh_listen})");
    let mut api_child: Option<tokio::process::Child> = None;
    let mut ssh_child: Option<tokio::process::Child> = None;
    let mut backoff_secs = 1u64;

    loop {
        let need_api = match api_child.as_mut() {
            None => true,
            Some(c) => c.try_wait()?.is_some(),
        };
        if need_api {
            let child = Command::new("nexus")
                .args(["connect", &format!("{device}/boxd-api"), "--listen", &api_listen])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .context("failed to launch nexus connect for boxd-api")?;
            eprintln!("[boxd connect] started boxd-api tunnel pid={:?}", child.id());
            api_child = Some(child);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if with_ssh {
            let need_ssh = match ssh_child.as_mut() {
                None => true,
                Some(c) => c.try_wait()?.is_some(),
            };
            if need_ssh {
                let child = Command::new("nexus")
                    .args(["connect", &format!("{device}/boxd-ssh"), "--listen", &ssh_listen])
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .context("failed to launch nexus connect for boxd-ssh")?;
                eprintln!("[boxd connect] started boxd-ssh tunnel pid={:?}", child.id());
                ssh_child = Some(child);
            }
        }

        let probe = Client {
            host_port: api_listen.clone(),
            token: String::new(),
            owner: None,
        };
        let healthy = matches!(probe.request("GET", "/v1/health", None, &[]).await, Ok((200, _)));
        if healthy {
            if backoff_secs > 1 {
                eprintln!("[boxd connect] healthy again at http://{api_listen}");
            }
            backoff_secs = 1;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                _ = tokio::time::sleep(Duration::from_secs(25)) => {}
            }
        } else {
            eprintln!("[boxd connect] health probe failed; restarting api tunnel in {backoff_secs}s");
            if let Some(mut c) = api_child.take() {
                let _ = c.kill().await;
            }
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
            }
            backoff_secs = (backoff_secs * 2).min(30);
        }
    }

    if let Some(mut c) = api_child {
        let _ = c.kill().await;
    }
    if let Some(mut c) = ssh_child {
        let _ = c.kill().await;
    }
    Ok(())
}
