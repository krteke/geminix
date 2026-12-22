mod checks;

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::http::uri::Authority;
use serde::{Deserialize, Serialize};

use crate::local_http::{LocalHttpError, get_json, request_raw, validate_loopback_host};
use crate::process::process_alive;

use super::session::HealthResponse;
use super::{CdpProbeResult, probe_cdp_status};
use checks::{TunnelProbe, build_doctor_report};

const DEFAULT_CLOUDFLARED_METRICS_PORT: u16 = 20241;
const CLOUDFLARED_PROBE_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorFormat {
    Text,
    Json,
}

#[derive(Clone, Debug)]
pub struct DoctorOptions {
    pub port: u16,
    pub cdp_port: u16,
    pub selectors_path: Option<PathBuf>,
    pub format: DoctorFormat,
    pub skip_cdp: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorCheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl DoctorCheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: DoctorCheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    port: u16,
    cdp_port: u16,
    skip_cdp: bool,
    gateway: Option<HealthResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tunnel: Option<TunnelProbe>,
    cdp: Option<CdpProbeResult>,
    checks: Vec<DoctorCheck>,
    next_steps: Vec<String>,
}

#[derive(Deserialize)]
struct NgrokResponse {
    tunnels: Vec<NgrokTunnel>,
}

#[derive(Deserialize)]
struct NgrokTunnel {
    public_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RuntimeState {
    tunnel: Option<RuntimeTunnel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RuntimeTunnel {
    id: u32,
    provider: Option<String>,
    domain: Option<String>,
}

#[derive(Deserialize)]
struct QuickTunnelResponse {
    hostname: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CloudflaredProcess {
    metrics_port: Option<u16>,
    config_path: Option<PathBuf>,
    targets_port: bool,
    is_quick_tunnel: bool,
}

fn https_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let raw_authority = rest.split(['/', '?', '#']).next()?;
    if raw_authority.contains(['@', '\\', '%']) {
        return None;
    }
    let authority: Authority = raw_authority.parse().ok()?;
    if authority.host().is_empty()
        || (authority.as_str() != authority.host() && authority.port_u16().is_none())
    {
        return None;
    }
    Some(format!("https://{authority}"))
}

fn normalize_https_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") {
        https_origin(trimmed)
    } else {
        https_origin(&format!("https://{trimmed}"))
    }
}

pub(super) fn default_cloudflared_config_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".cloudflared"))
}

fn split_loopback_host_port(authority: &str) -> Option<(&str, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host_inner, after_bracket) = rest.split_once(']')?;
        let port_str = after_bracket.strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok().filter(|&p| p != 0)?;
        let bracketed = &authority[..host_inner.len() + 2];
        validate_loopback_host(bracketed).ok()?;
        Some((bracketed, port))
    } else {
        let (host, port_str) = authority.rsplit_once(':')?;
        if host.contains(':') {
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p != 0)?;
        validate_loopback_host(host).ok()?;
        Some((host, port))
    }
}

fn parse_loopback_metrics_port(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    let host_port = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if !scheme.eq_ignore_ascii_case("http") {
            return None;
        }
        rest
    } else {
        trimmed
    };
    if host_port.contains(['/', '?', '#', '@']) {
        return None;
    }
    split_loopback_host_port(host_port).map(|(_, port)| port)
}

fn url_targets_port(raw: &str, target_port: u16) -> bool {
    let trimmed = raw.trim();
    let rest = trimmed
        .split_once("://")
        .map_or(trimmed, |(_, after)| after);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    split_loopback_host_port(authority).is_some_and(|(_, port)| port == target_port)
}

fn parse_cloudflared_cmdline(raw: &[u8], target_port: u16) -> Option<CloudflaredProcess> {
    let args: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    let bin = args.first()?;
    if Path::new(bin).file_name().and_then(|name| name.to_str()) != Some("cloudflared") {
        return None;
    }

    let mut saw_tunnel = false;
    let mut saw_tunnel_subcommand = false;
    let mut metrics_port = None;
    let mut config_path = None;
    let mut targets_port = false;
    let mut is_quick_tunnel = false;

    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(val) = arg.strip_prefix("--metrics=") {
            metrics_port = parse_loopback_metrics_port(val);
            i += 1;
            continue;
        }
        if arg == "--metrics" {
            if let Some(val) = args.get(i + 1) {
                metrics_port = parse_loopback_metrics_port(val);
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(val) = arg.strip_prefix("--config=") {
            if !val.trim().is_empty() {
                config_path = Some(PathBuf::from(val));
            }
            i += 1;
            continue;
        }
        if arg == "--config" {
            if let Some(val) = args.get(i + 1) {
                if !val.trim().is_empty() {
                    config_path = Some(PathBuf::from(val));
                }
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(val) = arg.strip_prefix("--url=") {
            is_quick_tunnel = true;
            targets_port |= url_targets_port(val, target_port);
            i += 1;
            continue;
        }
        if arg == "--url" {
            is_quick_tunnel = true;
            if let Some(val) = args.get(i + 1) {
                targets_port |= url_targets_port(val, target_port);
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        // Explicitly ignore --token / -t values and never store or log them.
        if arg.starts_with("--token=") {
            i += 1;
            continue;
        }
        if matches!(arg, "--token" | "-t") {
            i += if args.get(i + 1).is_some() { 2 } else { 1 };
            continue;
        }
        if matches!(
            arg,
            "--loglevel"
                | "--transport-loglevel"
                | "--logfile"
                | "--log-directory"
                | "--origincert"
                | "--credentials-file"
                | "--pidfile"
                | "--protocol"
                | "--edge-ip-version"
                | "--name"
                | "--hostname"
                | "--tag"
                | "--retries"
                | "--grace-period"
                | "--ha-connections"
                | "--region"
        ) {
            i += if args.get(i + 1).is_some() { 2 } else { 1 };
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }

        if !saw_tunnel {
            if arg == "tunnel" {
                saw_tunnel = true;
            } else {
                return None;
            }
        } else if !saw_tunnel_subcommand {
            saw_tunnel_subcommand = true;
            if matches!(
                arg,
                "login"
                    | "list"
                    | "create"
                    | "delete"
                    | "cleanup"
                    | "info"
                    | "token"
                    | "route"
                    | "ingress"
                    | "help"
                    | "ready"
            ) {
                return None;
            }
        }
        i += 1;
    }

    if !saw_tunnel {
        return None;
    }

    Some(CloudflaredProcess {
        metrics_port,
        config_path,
        targets_port,
        is_quick_tunnel,
    })
}

async fn scan_cloudflared_processes(proc_root: &Path, target_port: u16) -> Vec<CloudflaredProcess> {
    let mut entries = match tokio::fs::read_dir(proc_root).await {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut found = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if name_str.parse::<u32>().ok().is_none_or(|pid| pid == 0) {
            continue;
        }
        let cmdline_path = entry.path().join("cmdline");
        let Ok(raw) = tokio::fs::read(&cmdline_path).await else {
            continue;
        };
        if let Some(proc) = parse_cloudflared_cmdline(&raw, target_port) {
            found.push(proc);
        }
    }
    found
}

fn has_cloudflared_metric_prefix(body: &str) -> bool {
    body.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.starts_with('#') && trimmed.starts_with("cloudflared_tunnel_")
    })
}

fn prometheus_sample_value(rest_after_name: &str) -> Option<f64> {
    let trimmed = rest_after_name.trim_start();
    let after_labels = if let Some(inner) = trimmed.strip_prefix('{') {
        let mut in_quotes = false;
        let mut escaped = false;
        let mut end = None;
        for (idx, ch) in inner.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' if in_quotes => escaped = true,
                '"' => in_quotes = !in_quotes,
                '}' if !in_quotes => {
                    end = Some(idx);
                    break;
                }
                _ => {}
            }
        }
        &inner[end? + 1..]
    } else {
        trimmed
    };
    after_labels.split_whitespace().next()?.parse::<f64>().ok()
}

fn ha_connections_active(body: &str) -> bool {
    body.lines().any(|line| {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("cloudflared_tunnel_ha_connections") else {
            return false;
        };
        if !rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '{') {
            return false;
        }
        prometheus_sample_value(rest).is_some_and(|val| val.is_finite() && val > 0.0)
    })
}

fn extract_prometheus_label(labels: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let mut search_from = 0;
    while let Some(rel) = labels[search_from..].find(&needle) {
        let start = search_from + rel;
        let valid_boundary = start == 0
            || labels[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c == ',' || c.is_ascii_whitespace());
        let value_start = start + needle.len();
        if !valid_boundary {
            search_from = value_start;
            continue;
        }
        let mut out = String::new();
        let mut escaped = false;
        for ch in labels[value_start..].chars() {
            if escaped {
                out.push(ch);
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => return Some(out),
                _ => out.push(ch),
            }
        }
        return None;
    }
    None
}

fn extract_metrics_user_hostname(body: &str) -> Option<String> {
    let mut fallback = None;
    for line in body.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("cloudflared_tunnel_user_hostnames_counts") else {
            continue;
        };
        let Some(inner) = rest.strip_prefix('{') else {
            continue;
        };
        let mut in_quotes = false;
        let mut escaped = false;
        let mut end = None;
        for (idx, ch) in inner.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' if in_quotes => escaped = true,
                '"' => in_quotes = !in_quotes,
                '}' if !in_quotes => {
                    end = Some(idx);
                    break;
                }
                _ => {}
            }
        }
        let Some(end_idx) = end else {
            continue;
        };
        let labels = &inner[..end_idx];
        let Some(raw_host) = extract_prometheus_label(labels, "userHostname") else {
            continue;
        };
        let Some(origin) = normalize_https_origin(&raw_host) else {
            continue;
        };
        let count_positive = inner[end_idx + 1..]
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .is_some_and(|val| val.is_finite() && val > 0.0);
        if count_positive {
            return Some(origin);
        }
        if fallback.is_none() {
            fallback = Some(origin);
        }
    }
    fallback
}

fn strip_yaml_value(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(quoted) = trimmed.strip_prefix('"') {
        if let Some(end) = quoted.find('"') {
            return &quoted[..end];
        }
        return quoted.trim_end_matches('"');
    }
    if let Some(quoted) = trimmed.strip_prefix('\'') {
        if let Some(end) = quoted.find('\'') {
            return &quoted[..end];
        }
        return quoted.trim_end_matches('\'');
    }
    trimmed
        .split_once('#')
        .map_or(trimmed, |(before, _)| before)
        .trim()
}

fn extract_cloudflared_config_origin(yaml: &str, target_port: u16) -> Option<String> {
    let mut first_origin: Option<String> = None;
    let mut current_hostname: Option<String> = None;
    let mut current_matches_port = false;

    for raw_line in yaml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let is_list_item = trimmed.starts_with("- ");
        if is_list_item {
            if current_matches_port && current_hostname.is_some() {
                return current_hostname;
            }
            current_hostname = None;
            current_matches_port = false;
        }
        let content = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
        if let Some(val) = content.strip_prefix("hostname:") {
            let host = strip_yaml_value(val);
            if !host.is_empty()
                && !host.contains('*')
                && let Some(origin) = normalize_https_origin(host)
            {
                if first_origin.is_none() {
                    first_origin = Some(origin.clone());
                }
                current_hostname = Some(origin);
                if current_matches_port {
                    return current_hostname;
                }
            }
        } else if let Some(val) = content
            .strip_prefix("service:")
            .or_else(|| content.strip_prefix("url:"))
        {
            let svc = strip_yaml_value(val);
            if url_targets_port(svc, target_port) {
                current_matches_port = true;
                if current_hostname.is_some() {
                    return current_hostname;
                }
            }
        }
    }

    if current_matches_port && current_hostname.is_some() {
        return current_hostname;
    }
    first_origin
}

async fn read_cloudflared_config_origin(path: &Path, target_port: u16) -> Option<String> {
    if !tokio::fs::symlink_metadata(path).await.ok()?.is_file() {
        return None;
    }
    let content = tokio::fs::read_to_string(path).await.ok()?;
    extract_cloudflared_config_origin(&content, target_port)
}

async fn resolve_cloudflared_config_origin(
    processes: &[CloudflaredProcess],
    config_dir: Option<&Path>,
    target_port: u16,
) -> Option<String> {
    for proc in processes {
        if let Some(path) = &proc.config_path
            && let Some(origin) = read_cloudflared_config_origin(path, target_port).await
        {
            return Some(origin);
        }
    }
    let has_named = processes.iter().any(|p| !p.is_quick_tunnel);
    if has_named && let Some(dir) = config_dir {
        for name in ["config.yml", "config.yaml"] {
            let path = dir.join(name);
            if let Some(origin) = read_cloudflared_config_origin(&path, target_port).await {
                return Some(origin);
            }
        }
    }
    None
}

async fn probe_cloudflared_metrics_port(port: u16) -> Option<TunnelProbe> {
    match request_raw(port, "GET", "/quicktunnel", None, CLOUDFLARED_PROBE_TIMEOUT).await {
        Ok(resp) if (200..300).contains(&resp.status) => {
            if let Some(origin) = serde_json::from_str::<QuickTunnelResponse>(&resp.body)
                .ok()
                .and_then(|qt| qt.hostname)
                .and_then(|host| normalize_https_origin(&host))
            {
                return Some(TunnelProbe {
                    active: true,
                    provider: Some("cloudflared".into()),
                    public_origin: Some(origin),
                    source: Some("cloudflared_metrics".into()),
                });
            }
        }
        Ok(_) => {}
        Err(LocalHttpError::Io(_) | LocalHttpError::Timeout(_)) => return None,
        Err(_) => {}
    }

    let metrics = request_raw(port, "GET", "/metrics", None, CLOUDFLARED_PROBE_TIMEOUT)
        .await
        .ok()?;
    if !(200..300).contains(&metrics.status) || !has_cloudflared_metric_prefix(&metrics.body) {
        return None;
    }
    let active = ha_connections_active(&metrics.body)
        || request_raw(port, "GET", "/ready", None, CLOUDFLARED_PROBE_TIMEOUT)
            .await
            .is_ok_and(|resp| resp.status == 200);
    if !active {
        return None;
    }
    let public_origin = extract_metrics_user_hostname(&metrics.body);
    Some(TunnelProbe {
        active: true,
        provider: Some("cloudflared".into()),
        public_origin,
        source: Some("cloudflared_metrics".into()),
    })
}

async fn probe_cloudflared_with(
    proc_root: &Path,
    config_dir: Option<&Path>,
    default_metrics_port: Option<u16>,
    target_port: u16,
) -> Option<TunnelProbe> {
    let mut processes = scan_cloudflared_processes(proc_root, target_port).await;
    processes.sort_by_key(|p| !p.targets_port);

    let mut ports = Vec::new();
    for proc in &processes {
        if let Some(port) = proc.metrics_port
            && !ports.contains(&port)
        {
            ports.push(port);
        }
    }
    if let Some(port) = default_metrics_port
        && !ports.contains(&port)
    {
        ports.push(port);
    }

    for port in ports {
        if let Some(mut tunnel) = probe_cloudflared_metrics_port(port).await {
            if tunnel.public_origin.is_none() {
                tunnel.public_origin =
                    resolve_cloudflared_config_origin(&processes, config_dir, target_port).await;
            }
            return Some(tunnel);
        }
    }

    if processes.is_empty() {
        return None;
    }

    let public_origin =
        resolve_cloudflared_config_origin(&processes, config_dir, target_port).await;
    Some(TunnelProbe {
        active: true,
        provider: Some("cloudflared".into()),
        public_origin,
        source: Some("procfs".into()),
    })
}

async fn probe_cloudflared(port: u16) -> Option<TunnelProbe> {
    let config_dir = default_cloudflared_config_dir();
    probe_cloudflared_with(
        Path::new("/proc"),
        config_dir.as_deref(),
        Some(DEFAULT_CLOUDFLARED_METRICS_PORT),
        port,
    )
    .await
}

async fn probe_ngrok(port: u16) -> Option<TunnelProbe> {
    let response: NgrokResponse = get_json(port, "/api/tunnels", Duration::from_millis(500))
        .await
        .ok()?;
    let origin = response
        .tunnels
        .iter()
        .filter_map(|tunnel| tunnel.public_url.as_deref())
        .find_map(https_origin)?;
    Some(TunnelProbe {
        active: true,
        provider: Some("ngrok".into()),
        public_origin: Some(origin),
        source: Some("ngrok_api".into()),
    })
}

async fn read_runtime_tunnel_file(path: &Path) -> Option<TunnelProbe> {
    if !tokio::fs::symlink_metadata(path).await.ok()?.is_file() {
        return None;
    }
    let bytes = tokio::fs::read(path).await.ok()?;
    let tunnel = serde_json::from_slice::<RuntimeState>(&bytes)
        .ok()?
        .tunnel?;
    let provider = tunnel
        .provider
        .map(|provider| provider.trim().to_owned())
        .filter(|provider| {
            !provider.is_empty()
                && provider
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
        });
    let public_origin = tunnel.domain.as_deref().and_then(normalize_https_origin);
    if (provider.is_none() && public_origin.is_none())
        || tunnel.id == 0
        || !process_alive(tunnel.id)
    {
        return None;
    }
    Some(TunnelProbe {
        active: true,
        provider,
        public_origin,
        source: Some("runtime_state".into()),
    })
}

async fn probe_local_tunnel(gateway_ok: bool, port: u16) -> Option<TunnelProbe> {
    if let Some(tunnel) = probe_ngrok(4040).await {
        return Some(tunnel);
    }
    if let Some(tunnel) = probe_cloudflared(port).await {
        return Some(tunnel);
    }
    if !gateway_ok {
        return None;
    }
    let path = crate::paths::AppPaths::resolve()
        .ok()?
        .runtime_processes_file();
    read_runtime_tunnel_file(&path).await
}

pub async fn run_doctor(opts: DoctorOptions) -> i32 {
    let health_res = get_json::<HealthResponse>(opts.port, "/health", Duration::from_secs(2))
        .await
        .map_err(|e| e.to_string());
    let gateway_ok = health_res
        .as_ref()
        .is_ok_and(|health| health.status == "ok");
    let (tunnel_res, cdp_res) = tokio::join!(probe_local_tunnel(gateway_ok, opts.port), async {
        if opts.skip_cdp {
            None
        } else {
            Some(probe_cdp_status(opts.cdp_port, opts.selectors_path.as_deref()).await)
        }
    });
    let report = build_doctor_report(&opts, health_res, tunnel_res, cdp_res);

    match opts.format {
        DoctorFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
        }
        DoctorFormat::Text => print_text_report(&report),
    }

    if report.ok { 0 } else { 1 }
}

fn print_text_report(report: &DoctorReport) {
    for check in &report.checks {
        println!(
            "[{}] {}: {}",
            check.status.label(),
            check.name,
            check.detail
        );
        if let Some(hint) = &check.hint {
            println!("  Hint: {hint}");
        }
    }
    if report.ok {
        let warnings = report
            .checks
            .iter()
            .filter(|c| c.status == DoctorCheckStatus::Warn)
            .count();
        let ports = format!(
            "port={}, cdp_port={}, skip_cdp={}",
            report.port, report.cdp_port, report.skip_cdp
        );
        if warnings == 0 {
            println!("Summary: all active checks passed ({ports}).");
        } else {
            println!("Summary: all required checks passed ({ports}, warnings={warnings}).");
        }
    } else {
        let failures = report
            .checks
            .iter()
            .filter(|c| c.status == DoctorCheckStatus::Fail)
            .count();
        println!(
            "Summary: {failures} check(s) failed; resolve the Hint(s) above and re-run `geminix doctor`."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn ngrok_probe_uses_loopback_and_keeps_only_the_https_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            reader.read_line(&mut request).await.unwrap();
            assert_eq!(request, "GET /api/tunnels HTTP/1.1\r\n");
            loop {
                request.clear();
                assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
                if request == "\r\n" {
                    break;
                }
            }
            let body = r#"{"tunnels":[{"public_url":"http://insecure.example"},{"public_url":"https://account@invalid.example/"},{"public_url":"https://public.example:8443/some/path?tag=private#fragment"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let tunnel = probe_ngrok(port).await.unwrap();
        assert!(tunnel.active);
        assert_eq!(tunnel.provider.as_deref(), Some("ngrok"));
        assert_eq!(
            tunnel.public_origin.as_deref(),
            Some("https://public.example:8443")
        );
        assert_eq!(tunnel.source.as_deref(), Some("ngrok_api"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn runtime_tunnel_uses_live_metadata_and_rejects_invalid_state() {
        assert!(!process_alive(0));
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::paths::AppPaths::from_base(dir.path());
        let state = paths.runtime_processes_file();
        assert!(read_runtime_tunnel_file(&state).await.is_none());
        std::fs::create_dir_all(&paths.runtime_dir).unwrap();
        let id = std::process::id();
        let metadata = serde_json::json!({
            "Tunnel": { "Id": id, "Provider": "cloudflared", "Domain": "HTTPS://public.example/path?query" }
        });
        std::fs::write(&state, metadata.to_string()).unwrap();
        let tunnel = read_runtime_tunnel_file(&state).await.unwrap();
        assert!(tunnel.active);
        assert_eq!(tunnel.provider.as_deref(), Some("cloudflared"));
        assert_eq!(
            tunnel.public_origin.as_deref(),
            Some("https://public.example")
        );
        assert_eq!(tunnel.source.as_deref(), Some("runtime_state"));

        assert_eq!(parse_loopback_metrics_port("[::1]:20241"), Some(20241));
        assert_eq!(parse_loopback_metrics_port("::1:20241"), None);
        assert!(url_targets_port("http://[::1]:3006/mcp", 3006));
        assert!(!url_targets_port("http://[::]:3006/mcp", 3006));

        for metadata in [
            serde_json::json!({"Tunnel": null}),
            serde_json::json!({"Tunnel": {"Id": 0, "Provider": "cloudflared"}}),
            serde_json::json!({"Tunnel": {"Id": id, "Provider": " ", "Domain": ""}}),
        ] {
            std::fs::write(&state, metadata.to_string()).unwrap();
            assert!(read_runtime_tunnel_file(&state).await.is_none());
        }
    }

    async fn spawn_mock_http(
        responses: Vec<(&'static str, u16, &'static str)>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            for (expected_path, status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("GET {expected_path} HTTP/1.1\r\n"));
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    503 => "Service Unavailable",
                    _ => "Status",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        (port, handle)
    }

    fn write_proc_cmdline(proc_root: &Path, pid: u32, args: &[&str]) {
        let dir = proc_root.join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let mut bytes = Vec::new();
        for arg in args {
            bytes.extend_from_slice(arg.as_bytes());
            bytes.push(0);
        }
        std::fs::write(dir.join("cmdline"), bytes).unwrap();
    }

    #[tokio::test]
    async fn cloudflared_quicktunnel_metrics_uses_proc_metrics_port_and_origin() {
        let proc_dir = tempfile::tempdir().unwrap();
        let (port, server) = spawn_mock_http(vec![(
            "/quicktunnel",
            200,
            r#"{"hostname":"swift-fox.trycloudflare.com"}"#,
        )])
        .await;
        write_proc_cmdline(
            proc_dir.path(),
            4242,
            &[
                "/usr/bin/cloudflared",
                "tunnel",
                "--metrics",
                &format!("127.0.0.1:{port}"),
                "--url",
                "http://127.0.0.1:3006",
            ],
        );

        let tunnel = probe_cloudflared_with(proc_dir.path(), None, None, 3006)
            .await
            .unwrap();
        assert!(tunnel.active);
        assert_eq!(tunnel.provider.as_deref(), Some("cloudflared"));
        assert_eq!(
            tunnel.public_origin.as_deref(),
            Some("https://swift-fox.trycloudflare.com")
        );
        assert_eq!(tunnel.source.as_deref(), Some("cloudflared_metrics"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cloudflared_metrics_extracts_named_tunnel_origin_and_verifies_readiness() {
        let proc_dir = tempfile::tempdir().unwrap();
        let metrics_body = concat!(
            "# HELP cloudflared_tunnel_ha_connections Number of HA connections\n",
            "cloudflared_tunnel_ha_connections 4\n",
            "cloudflared_tunnel_user_hostnames_counts{userHostname=\"https://mcp.example.com/path\"} 2\n",
        );
        let (port, server) = spawn_mock_http(vec![
            ("/quicktunnel", 404, "not found"),
            ("/metrics", 200, metrics_body),
        ])
        .await;

        let tunnel = probe_cloudflared_with(proc_dir.path(), None, Some(port), 3006)
            .await
            .unwrap();
        assert!(tunnel.active);
        assert_eq!(tunnel.provider.as_deref(), Some("cloudflared"));
        assert_eq!(
            tunnel.public_origin.as_deref(),
            Some("https://mcp.example.com")
        );
        assert_eq!(tunnel.source.as_deref(), Some("cloudflared_metrics"));
        server.await.unwrap();

        // When ha_connections is 0, GET /ready 200 still confirms readiness.
        let zero_ha_body = concat!(
            "cloudflared_tunnel_ha_connections 0\n",
            "cloudflared_tunnel_user_hostnames_counts{userHostname=\"https://ready.example.com\"} 1\n",
        );
        let (ready_port, ready_server) = spawn_mock_http(vec![
            ("/quicktunnel", 200, r#"{"hostname":""}"#),
            ("/metrics", 200, zero_ha_body),
            ("/ready", 200, r#"{"status":200}"#),
        ])
        .await;
        let ready_tunnel = probe_cloudflared_with(proc_dir.path(), None, Some(ready_port), 3006)
            .await
            .unwrap();
        assert_eq!(
            ready_tunnel.public_origin.as_deref(),
            Some("https://ready.example.com")
        );
        assert_eq!(ready_tunnel.source.as_deref(), Some("cloudflared_metrics"));
        ready_server.await.unwrap();
    }

    #[tokio::test]
    async fn cloudflared_rejects_false_positive_metrics_port_and_non_loopback_metrics_flag() {
        let proc_dir = tempfile::tempdir().unwrap();
        let (port, server) = spawn_mock_http(vec![
            ("/quicktunnel", 404, "not found"),
            (
                "/metrics",
                200,
                "process_cpu_seconds_total 12.3\nhttp_requests_total 99\n",
            ),
        ])
        .await;
        assert!(
            probe_cloudflared_with(proc_dir.path(), None, Some(port), 3006)
                .await
                .is_none()
        );
        server.await.unwrap();

        assert_eq!(parse_loopback_metrics_port("0.0.0.0:20241"), None);
        assert_eq!(parse_loopback_metrics_port("192.168.1.5:20241"), None);
        assert_eq!(parse_loopback_metrics_port("example.com:20241"), None);
        assert_eq!(parse_loopback_metrics_port("localhost:20245"), Some(20245));
        assert_eq!(parse_loopback_metrics_port("127.0.0.1:20241"), Some(20241));
    }

    #[tokio::test]
    async fn cloudflared_procfs_fallback_reads_named_config_and_ignores_token() {
        let proc_dir = tempfile::tempdir().unwrap();
        let cfg_dir = tempfile::tempdir().unwrap();
        let explicit_cfg = cfg_dir.path().join("custom.yml");
        std::fs::write(
            &explicit_cfg,
            concat!(
                "tunnel: demo\n",
                "ingress:\n",
                "  - hostname: other.example.com\n",
                "    service: http://127.0.0.1:8080\n",
                "  - hostname: mcp.example.com\n",
                "    service: http://127.0.0.1:3006\n",
                "  - service: http_status:404\n",
            ),
        )
        .unwrap();

        // Named tunnel with explicit --config and unreachable metrics falls back to procfs + YAML hostname.
        write_proc_cmdline(
            proc_dir.path(),
            5001,
            &[
                "/usr/local/bin/cloudflared",
                "tunnel",
                "--config",
                explicit_cfg.to_str().unwrap(),
                "run",
                "demo",
            ],
        );
        let tunnel = probe_cloudflared_with(proc_dir.path(), None, None, 3006)
            .await
            .unwrap();
        assert!(tunnel.active);
        assert_eq!(tunnel.provider.as_deref(), Some("cloudflared"));
        assert_eq!(
            tunnel.public_origin.as_deref(),
            Some("https://mcp.example.com")
        );
        assert_eq!(tunnel.source.as_deref(), Some("procfs"));

        // Named tunnel with --token and no config falls back to procfs with public_origin=None.
        let token_proc = tempfile::tempdir().unwrap();
        write_proc_cmdline(
            token_proc.path(),
            5002,
            &[
                "cloudflared",
                "tunnel",
                "run",
                "--token",
                "super-secret-token-value",
            ],
        );
        let token_tunnel = probe_cloudflared_with(token_proc.path(), None, None, 3006)
            .await
            .unwrap();
        assert!(token_tunnel.active);
        assert_eq!(token_tunnel.provider.as_deref(), Some("cloudflared"));
        assert_eq!(token_tunnel.public_origin, None);
        assert_eq!(token_tunnel.source.as_deref(), Some("procfs"));

        // Non-running management subcommand like `cloudflared tunnel list` is ignored.
        let mgmt_proc = tempfile::tempdir().unwrap();
        write_proc_cmdline(mgmt_proc.path(), 5003, &["cloudflared", "tunnel", "list"]);
        assert!(
            probe_cloudflared_with(mgmt_proc.path(), Some(cfg_dir.path()), None, 3006)
                .await
                .is_none()
        );
    }
}
