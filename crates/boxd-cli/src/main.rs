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
  images                                         List available guest rootfs images
  ls [--owner O] [--label K=V]                   List VMs
  create [--project P] [--name N] [--owner O] [--mem M] [--vcpus V] [--repo URL] [--ref REF] [--branch B] [--image NAME] [--stopped-ttl S] [--ttl-protected] [--cache-rw]
  get <vm>                                       Get VM details
  exec <vm> <cmd> [--async] [--build] [--detach-on-timeout] [--timeout S] [--idem K]
  logs <task_id> [--offset N] [--limit N] [--stream stdout|stderr] [--follow]
  events <vm> [--limit N]                        Show persistent VM lifecycle events
  netcheck <vm>                                  Run L2 DNS/USTC/rustfs/GitHub diagnostics
  ssh <vm> [--port 2222] [-- <remote_cmd>...]    SSH via username-routing gateway
  delete <vm> --yes                              Destroy VM with confirmation
  ttl <vm> [--stopped-ttl S] [--clear-ttl] [--protect | --unprotect]
  ttl-sweep [--apply] [--ttl-secs N] [--action archive|reclaim] [--vm ID] [--project P] [--owner O]
  cache stats                                    Show sccache storage & LRU stats
  cache namespaces                               List sccache namespace grants
  cache grant --project P --branch B [--vm ID] [--max-bytes N] [--fallback P1,P2] [--read-only] [--allow-protected-write]
  cache revoke <id>                              Revoke a cache namespace grant
  cache evict [--dry-run] [--namespace ID] [--max-bytes N]
  cache sync                                     Sync upstream rustfs object metadata
  costs [--project P] [--owner O] [--token ID] [--include-deleted]
  quota list                                     List configured resource quotas
  quota set --scope project|owner|token --id ID [--max-vms N] [--max-running N] [--max-disk-bytes N] [--max-runtime-secs N] [--max-cache-bytes N]
  quota delete --scope project|owner|token --id ID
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
                "async"
                    | "build"
                    | "detach-on-timeout"
                    | "follow"
                    | "yes"
                    | "no-ssh"
                    | "ttl-protected"
                    | "cache-rw"
                    | "read-only"
                    | "allow-protected-write"
                    | "dry-run"
                    | "include-protected"
                    | "include-deleted"
                    | "clear-ttl"
                    | "protect"
                    | "unprotect"
                    | "apply"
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

fn flag_bool(flags: &HashMap<String, String>, key: &str) -> Result<Option<bool>> {
    let Some(raw) = flags.get(key) else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(Some(true)),
        "false" | "0" | "no" => Ok(Some(false)),
        _ => bail!("invalid boolean value for --{key}: {raw}"),
    }
}

fn parse_non_neg_i64(flags: &HashMap<String, String>, key: &str) -> Result<Option<i64>> {
    let Some(raw) = flags.get(key) else {
        return Ok(None);
    };
    let val: i64 = raw
        .trim()
        .parse()
        .with_context(|| format!("invalid integer for --{key}: {raw}"))?;
    if val < 0 {
        bail!("--{key} must be >= 0");
    }
    Ok(Some(val))
}

fn parse_u64(flags: &HashMap<String, String>, key: &str) -> Result<Option<u64>> {
    let Some(raw) = flags.get(key) else {
        return Ok(None);
    };
    let val: u64 = raw
        .trim()
        .parse()
        .with_context(|| format!("invalid unsigned integer for --{key}: {raw}"))?;
    Ok(Some(val))
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn build_create_body(flags: &HashMap<String, String>) -> Result<Value> {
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
    if let Some(b) = flags.get("branch") {
        body["branch"] = json!(b);
    }
    if let Some(img) = flags.get("image") {
        body["image"] = json!(img);
    }
    if let Some(ttl) = parse_non_neg_i64(flags, "stopped-ttl")? {
        body["stopped_ttl_secs"] = json!(ttl);
    }
    if let Some(prot) = flag_bool(flags, "ttl-protected")? {
        body["ttl_protected"] = json!(prot);
    }
    if let Some(cache_rw) = flag_bool(flags, "cache-rw")? {
        body["cache_namespace_rw"] = json!(cache_rw);
    }
    Ok(body)
}

fn build_cache_grant_body(flags: &HashMap<String, String>) -> Result<Value> {
    let project = flags
        .get("project")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .context("usage: boxd cache grant --project <p> --branch <b> [--vm <id>] [--max-bytes <n>] [--fallback <p1,p2>] [--read-only] [--allow-protected-write]")?;
    let branch = flags
        .get("branch")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .context("usage: boxd cache grant --project <p> --branch <b> [--vm <id>] [--max-bytes <n>] [--fallback <p1,p2>] [--read-only] [--allow-protected-write]")?;
    let read_only = flag_bool(flags, "read-only")?.unwrap_or(false);
    let mut body = json!({
        "project_id": project,
        "branch": branch,
        "writable": !read_only,
    });
    if let Some(vm) = flags.get("vm").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        body["vm_id"] = json!(vm);
    }
    if let Some(max_bytes) = parse_u64(flags, "max-bytes")? {
        body["max_bytes"] = json!(max_bytes);
    }
    if let Some(fb) = flags.get("fallback") {
        let prefixes: Vec<String> = fb
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        body["fallback_prefixes"] = json!(prefixes);
    }
    if let Some(allow_prot) = flag_bool(flags, "allow-protected-write")? {
        body["allow_protected_write"] = json!(allow_prot);
    }
    Ok(body)
}

fn build_cache_evict_body(flags: &HashMap<String, String>) -> Result<Value> {
    let dry_run = flag_bool(flags, "dry-run")?.unwrap_or(false);
    let mut body = json!({
        "dry_run": dry_run,
    });
    if let Some(ns) = flags.get("namespace").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        body["namespace_id"] = json!(ns);
    }
    if let Some(max_bytes) = parse_u64(flags, "max-bytes")? {
        body["max_bytes"] = json!(max_bytes);
    }
    if let Some(inc_prot) = flag_bool(flags, "include-protected")? {
        body["include_protected"] = json!(inc_prot);
    }
    Ok(body)
}

fn build_costs_path(flags: &HashMap<String, String>) -> Result<String> {
    let mut qs = Vec::new();
    if let Some(p) = flags.get("project").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        qs.push(format!("project_id={}", url_encode(p)));
    }
    if let Some(o) = flags.get("owner").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        qs.push(format!("owner={}", url_encode(o)));
    }
    if let Some(t) = flags.get("token").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        qs.push(format!("token_id={}", url_encode(t)));
    }
    if let Some(inc) = flag_bool(flags, "include-deleted")? {
        qs.push(format!("include_deleted={inc}"));
    }
    if qs.is_empty() {
        Ok("/v1/costs".to_string())
    } else {
        Ok(format!("/v1/costs?{}", qs.join("&")))
    }
}

fn validate_quota_scope(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "project" => Ok("project"),
        "owner" => Ok("owner"),
        "token" => Ok("token"),
        _ => bail!("invalid --scope '{raw}': expected project, owner, or token"),
    }
}

fn build_quota_set_body(flags: &HashMap<String, String>) -> Result<Value> {
    let scope_raw = flags
        .get("scope")
        .context("usage: boxd quota set --scope <project|owner|token> --id <scope_id> [--max-vms <n>] [--max-running <n>] [--max-disk-bytes <n>] [--max-runtime-secs <n>] [--max-cache-bytes <n>]")?;
    let scope = validate_quota_scope(scope_raw)?;
    let scope_id = flags
        .get("id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .context("usage: boxd quota set --scope <project|owner|token> --id <scope_id> ...")?;
    let mut body = json!({
        "scope_type": scope,
        "scope_id": scope_id,
    });
    if let Some(v) = parse_non_neg_i64(flags, "max-vms")? {
        body["max_vms"] = json!(v);
    }
    if let Some(v) = parse_non_neg_i64(flags, "max-running")? {
        body["max_running_vms"] = json!(v);
    }
    if let Some(v) = parse_non_neg_i64(flags, "max-disk-bytes")? {
        body["max_disk_bytes"] = json!(v);
    }
    if let Some(v) = parse_non_neg_i64(flags, "max-runtime-secs")? {
        body["max_runtime_secs"] = json!(v);
    }
    if let Some(v) = parse_non_neg_i64(flags, "max-cache-bytes")? {
        body["max_cache_bytes"] = json!(v);
    }
    Ok(body)
}

fn build_quota_delete_path(flags: &HashMap<String, String>) -> Result<String> {
    let scope_raw = flags
        .get("scope")
        .context("usage: boxd quota delete --scope <project|owner|token> --id <scope_id>")?;
    let scope = validate_quota_scope(scope_raw)?;
    let scope_id = flags
        .get("id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .context("usage: boxd quota delete --scope <project|owner|token> --id <scope_id>")?;
    Ok(format!("/v1/quotas/{scope}/{}", url_encode(scope_id)))
}

fn build_ttl_body(flags: &HashMap<String, String>) -> Result<Value> {
    let protect = flag_bool(flags, "protect")?.unwrap_or(false);
    let unprotect = flag_bool(flags, "unprotect")?.unwrap_or(false);
    if protect && unprotect {
        bail!("cannot specify both --protect and --unprotect");
    }
    let clear_ttl = flag_bool(flags, "clear-ttl")?.unwrap_or(false);
    let stopped_ttl = parse_non_neg_i64(flags, "stopped-ttl")?;
    if stopped_ttl.is_some() && clear_ttl {
        bail!("cannot specify both --stopped-ttl and --clear-ttl");
    }
    if stopped_ttl.is_none() && !clear_ttl && !protect && !unprotect {
        bail!("usage: boxd ttl <vm_id> [--stopped-ttl <secs>] [--clear-ttl] [--protect | --unprotect]");
    }
    let mut body = json!({});
    if let Some(secs) = stopped_ttl {
        body["stopped_ttl_secs"] = json!(secs);
    } else if clear_ttl {
        body["stopped_ttl_secs"] = Value::Null;
        body["clear_ttl"] = json!(true);
    }
    if protect {
        body["ttl_protected"] = json!(true);
    } else if unprotect {
        body["ttl_protected"] = json!(false);
    }
    Ok(body)
}

fn build_ttl_sweep_body(flags: &HashMap<String, String>) -> Result<Value> {
    let apply = flag_bool(flags, "apply")?.unwrap_or(false);
    let mut body = json!({
        "dry_run": !apply,
    });
    if let Some(ttl_secs) = parse_non_neg_i64(flags, "ttl-secs")? {
        body["ttl_secs"] = json!(ttl_secs);
    }
    if let Some(action_raw) = flags.get("action") {
        let action = match action_raw.trim().to_ascii_lowercase().as_str() {
            "archive" => "archive",
            "reclaim" => "reclaim",
            _ => bail!("invalid --action '{action_raw}': expected archive or reclaim"),
        };
        body["action"] = json!(action);
    }
    if let Some(vm_raw) = flags.get("vm") {
        let vm_ids: Vec<String> = vm_raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !vm_ids.is_empty() {
            body["vm_ids"] = json!(vm_ids);
        }
    }
    if let Some(project) = flags.get("project").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        body["project_id"] = json!(project);
    }
    if let Some(owner) = flags.get("owner").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        body["owner"] = json!(owner);
    }
    if let Some(label) = flags.get("label").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        body["label"] = json!(label);
    }
    Ok(body)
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
        "images" => {
            let (s, b) = client.request("GET", "/v1/images", None, &[]).await?;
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
            let body = build_create_body(&flags)?;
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
        "cache" => match pos.first().map(String::as_str) {
            Some("stats") => {
                let (s, b) = client.request("GET", "/v1/cache/stats", None, &[]).await?;
                pretty_print(s, &b)?;
            }
            Some("namespaces") => {
                let (s, b) = client.request("GET", "/v1/cache/namespaces", None, &[]).await?;
                pretty_print(s, &b)?;
            }
            Some("grant") => {
                let body = build_cache_grant_body(&flags)?;
                let (s, b) = client
                    .request("POST", "/v1/cache/namespaces", Some(&body), &[])
                    .await?;
                pretty_print(s, &b)?;
            }
            Some("revoke") => {
                let id = pos.get(1).context("usage: boxd cache revoke <id>")?;
                let (s, b) = client
                    .request("DELETE", &format!("/v1/cache/namespaces/{}", url_encode(id)), None, &[])
                    .await?;
                pretty_print(s, &b)?;
            }
            Some("evict") => {
                let body = build_cache_evict_body(&flags)?;
                let (s, b) = client
                    .request("POST", "/v1/cache/evict", Some(&body), &[])
                    .await?;
                pretty_print(s, &b)?;
            }
            Some("sync") => {
                let body = json!({});
                let (s, b) = client
                    .request("POST", "/v1/cache/sync", Some(&body), &[])
                    .await?;
                pretty_print(s, &b)?;
            }
            _ => bail!("usage: boxd cache stats | namespaces | grant ... | revoke <id> | evict ... | sync"),
        },
        "costs" => {
            let path = build_costs_path(&flags)?;
            let (s, b) = client.request("GET", &path, None, &[]).await?;
            pretty_print(s, &b)?;
        }
        "quota" => match pos.first().map(String::as_str) {
            Some("list") | Some("ls") => {
                let (s, b) = client.request("GET", "/v1/quotas", None, &[]).await?;
                pretty_print(s, &b)?;
            }
            Some("set") => {
                let body = build_quota_set_body(&flags)?;
                let (s, b) = client.request("PUT", "/v1/quotas", Some(&body), &[]).await?;
                pretty_print(s, &b)?;
            }
            Some("delete") => {
                let path = build_quota_delete_path(&flags)?;
                let (s, b) = client.request("DELETE", &path, None, &[]).await?;
                pretty_print(s, &b)?;
            }
            _ => bail!("usage: boxd quota list | set ... | delete ..."),
        },
        "ttl" => {
            let vm = pos.first().context("usage: boxd ttl <vm_id> [--stopped-ttl <secs>] [--clear-ttl] [--protect | --unprotect]")?;
            let body = build_ttl_body(&flags)?;
            let (s, b) = client
                .request("PUT", &format!("/v1/vms/{}/ttl", url_encode(vm)), Some(&body), &[])
                .await?;
            pretty_print(s, &b)?;
        }
        "ttl-sweep" => {
            let body = build_ttl_sweep_body(&flags)?;
            let (s, b) = client
                .request("POST", "/v1/admin/vms/ttl-sweep", Some(&body), &[])
                .await?;
            pretty_print(s, &b)?;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_flags_handles_new_boolean_flags_without_eating_positionals() {
        let (pos, flags) = parse_flags(&args(&[
            "--protect",
            "vm-1",
            "--ttl-protected",
            "--cache-rw",
            "--dry-run",
            "--apply",
            "--include-deleted",
            "--read-only",
            "--allow-protected-write",
            "--clear-ttl",
        ]));
        assert_eq!(pos, vec!["vm-1"]);
        for k in [
            "protect",
            "ttl-protected",
            "cache-rw",
            "dry-run",
            "apply",
            "include-deleted",
            "read-only",
            "allow-protected-write",
            "clear-ttl",
        ] {
            assert_eq!(flags.get(k).map(String::as_str), Some("true"));
        }
    }

    #[test]
    fn build_create_body_includes_p2_fields_only_when_passed() {
        let (_, minimal_flags) = parse_flags(&args(&["--project", "p1"]));
        let minimal = build_create_body(&minimal_flags).unwrap();
        assert_eq!(minimal["project_id"], "p1");
        assert!(minimal.get("image").is_none());
        assert!(minimal.get("stopped_ttl_secs").is_none());
        assert!(minimal.get("ttl_protected").is_none());
        assert!(minimal.get("cache_namespace_rw").is_none());

        let (_, full_flags) = parse_flags(&args(&[
            "--project",
            "android",
            "--image",
            "android-build-v1",
            "--stopped-ttl",
            "3600",
            "--ttl-protected",
            "--cache-rw",
        ]));
        let full = build_create_body(&full_flags).unwrap();
        assert_eq!(full["image"], "android-build-v1");
        assert_eq!(full["stopped_ttl_secs"], 3600);
        assert_eq!(full["ttl_protected"], true);
        assert_eq!(full["cache_namespace_rw"], true);
    }

    #[test]
    fn build_cache_grant_and_evict_payloads() {
        let (_, flags) = parse_flags(&args(&[
            "grant",
            "--project",
            "nexus",
            "--branch",
            "feat/p2",
            "--vm",
            "vm-9",
            "--max-bytes",
            "1048576",
            "--fallback",
            "medivhc-nexus-next/, projects/nexus/branches/main/",
            "--read-only",
            "--allow-protected-write",
        ]));
        let grant = build_cache_grant_body(&flags).unwrap();
        assert_eq!(grant["project_id"], "nexus");
        assert_eq!(grant["branch"], "feat/p2");
        assert_eq!(grant["vm_id"], "vm-9");
        assert_eq!(grant["max_bytes"], 1048576u64);
        assert_eq!(
            grant["fallback_prefixes"],
            json!(["medivhc-nexus-next/", "projects/nexus/branches/main/"])
        );
        assert_eq!(grant["writable"], false);
        assert_eq!(grant["allow_protected_write"], true);

        let (_, evict_flags) = parse_flags(&args(&[
            "evict",
            "--dry-run",
            "--namespace",
            "cns-1",
            "--max-bytes",
            "2048",
        ]));
        let evict = build_cache_evict_body(&evict_flags).unwrap();
        assert_eq!(evict["dry_run"], true);
        assert_eq!(evict["namespace_id"], "cns-1");
        assert_eq!(evict["max_bytes"], 2048u64);
    }

    #[test]
    fn build_costs_and_quota_requests() {
        let (_, cost_flags) = parse_flags(&args(&[
            "--project",
            "p 1",
            "--owner",
            "alice",
            "--token",
            "tok-1",
            "--include-deleted",
        ]));
        assert_eq!(
            build_costs_path(&cost_flags).unwrap(),
            "/v1/costs?project_id=p%201&owner=alice&token_id=tok-1&include_deleted=true"
        );

        let (_, qset_flags) = parse_flags(&args(&[
            "set",
            "--scope",
            "project",
            "--id",
            "p1",
            "--max-vms",
            "10",
            "--max-running",
            "2",
            "--max-disk-bytes",
            "1073741824",
            "--max-runtime-secs",
            "7200",
            "--max-cache-bytes",
            "536870912",
        ]));
        let qset = build_quota_set_body(&qset_flags).unwrap();
        assert_eq!(qset["scope_type"], "project");
        assert_eq!(qset["scope_id"], "p1");
        assert_eq!(qset["max_vms"], 10);
        assert_eq!(qset["max_running_vms"], 2);
        assert_eq!(qset["max_disk_bytes"], 1073741824);
        assert_eq!(qset["max_runtime_secs"], 7200);
        assert_eq!(qset["max_cache_bytes"], 536870912);

        let (_, qdel_flags) = parse_flags(&args(&["delete", "--scope", "owner", "--id", "alice"]));
        assert_eq!(
            build_quota_delete_path(&qdel_flags).unwrap(),
            "/v1/quotas/owner/alice"
        );

        let (_, bad_scope) = parse_flags(&args(&["delete", "--scope", "global", "--id", "x"]));
        assert!(build_quota_delete_path(&bad_scope).is_err());
    }

    #[test]
    fn build_ttl_and_ttl_sweep_payloads() {
        let (_, ttl_flags) = parse_flags(&args(&["vm-1", "--stopped-ttl", "1800", "--protect"]));
        let ttl = build_ttl_body(&ttl_flags).unwrap();
        assert_eq!(ttl["stopped_ttl_secs"], 1800);
        assert_eq!(ttl["ttl_protected"], true);

        let (_, clear_flags) = parse_flags(&args(&["vm-1", "--clear-ttl", "--unprotect"]));
        let cleared = build_ttl_body(&clear_flags).unwrap();
        assert_eq!(cleared["stopped_ttl_secs"], Value::Null);
        assert_eq!(cleared["clear_ttl"], true);
        assert_eq!(cleared["ttl_protected"], false);

        let (_, conflict_flags) = parse_flags(&args(&["vm-1", "--protect", "--unprotect"]));
        assert!(build_ttl_body(&conflict_flags).is_err());

        let (_, sweep_default_flags) = parse_flags(&args(&[]));
        let sweep_default = build_ttl_sweep_body(&sweep_default_flags).unwrap();
        assert_eq!(sweep_default["dry_run"], true);

        let (_, sweep_apply_flags) = parse_flags(&args(&[
            "--apply",
            "--ttl-secs",
            "3600",
            "--action",
            "archive",
            "--vm",
            "vm-a,vm-b",
            "--project",
            "p1",
            "--owner",
            "alice",
        ]));
        let sweep_apply = build_ttl_sweep_body(&sweep_apply_flags).unwrap();
        assert_eq!(sweep_apply["dry_run"], false);
        assert_eq!(sweep_apply["ttl_secs"], 3600);
        assert_eq!(sweep_apply["action"], "archive");
        assert_eq!(sweep_apply["vm_ids"], json!(["vm-a", "vm-b"]));
        assert_eq!(sweep_apply["project_id"], "p1");
        assert_eq!(sweep_apply["owner"], "alice");
    }
}
