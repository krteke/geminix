use std::path::Path;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::checks::{TunnelProbe, cdp_launch_hint_for};
use super::*;
use crate::browser::ProfileLockStatus;
use crate::delegate::DoctorCheckStatus::{Fail, Pass, Skip, Warn};
use crate::gemini_dom::PageProbe;

fn build_doctor_report_with_cloudflared_dir(
    opts: &DoctorOptions,
    health_res: Result<HealthResponse, String>,
    tunnel_res: Option<TunnelProbe>,
    cdp_res: Option<Result<CdpProbeResult, String>>,
    cloudflared_dir: Option<&Path>,
) -> DoctorReport {
    opts.build_report_with_context(health_res, tunnel_res, cdp_res, cloudflared_dir, None, None)
}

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

fn options(skip_cdp: bool) -> DoctorOptions {
    DoctorOptions {
        port: 3006,
        cdp_port: 9222,
        selectors_path: None,
        format: DoctorFormat::Json,
        skip_cdp,
    }
}

fn healthy_gateway(delegate: bool) -> Result<HealthResponse, String> {
    Ok(HealthResponse {
        status: "ok".into(),
        version: Some("0.5.1".into()),
        tools: Some(10),
        delegate: Some(delegate),
        redaction: None,
        root: Some("/home/user/repo".into()),
        workspaces: Vec::new(),
        fs_mode: Some("sandbox".into()),
        unrestricted_fs: Some(false),
    })
}

fn ready_cdp(lang: Option<&str>) -> CdpProbeResult {
    CdpProbeResult {
        ok: true,
        cdp_port: 9222,
        page_tabs: 1,
        gemini_tab_found: true,
        gemini_tab: None,
        probe: Some(PageProbe {
            url: "https://gemini.google.com/app/abc".into(),
            ready_state: "complete".into(),
            logged_in: true,
            input_ready: true,
            ui_mode: Some("task".into()),
            web_model: Some("Hydrogen".into()),
            page_lang: lang.map(str::to_owned),
            ..Default::default()
        }),
        error: None,
        hint: None,
    }
}

fn named_check<'a>(report: &'a DoctorReport, name: &str) -> &'a DoctorCheck {
    report.checks.iter().find(|c| c.name == name).unwrap()
}

#[test]
fn tunnel_absence_warns_without_failing_even_when_cdp_is_skipped() {
    let mut opts = options(true);
    opts.port = 4123;
    let report =
        build_doctor_report_with_cloudflared_dir(&opts, healthy_gateway(false), None, None, None);
    assert!(report.ok);
    assert_eq!(named_check(&report, "gateway").status, Pass);
    let tunnel = named_check(&report, "tunnel");
    assert_eq!(tunnel.status, Warn);
    let hint = tunnel.hint.as_deref().unwrap();
    assert!(hint.contains("public HTTPS tunnel"));
    assert!(hint.contains("cloudflared tunnel --url http://127.0.0.1:4123"));
    assert!(hint.contains("ngrok http 127.0.0.1:4123"));
    assert!(!hint.contains("config.yml"));
    assert!(report.checks[2..].iter().all(|check| check.status == Skip));
    assert_eq!(report.next_steps, [tunnel.hint.clone().unwrap()]);
    assert!(
        serde_json::to_value(report)
            .unwrap()
            .get("tunnel")
            .is_none()
    );
}

#[test]
fn tunnel_absence_notes_existing_cloudflared_config_conflict() {
    for filename in ["config.yml", "config.yaml"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(filename), "tunnel: demo\n").unwrap();
        let report = build_doctor_report_with_cloudflared_dir(
            &options(true),
            healthy_gateway(false),
            None,
            None,
            Some(dir.path()),
        );
        let hint = named_check(&report, "tunnel").hint.as_deref().unwrap();
        assert!(hint.contains("cloudflared tunnel --url http://127.0.0.1:3006"));
        assert!(hint.contains(filename), "{hint}");
        assert!(hint.contains("Quick Tunnel"), "{hint}");
    }
}

#[test]
fn active_tunnel_passes_and_serializes_provider_origin_and_source() {
    let tunnel = TunnelProbe {
        active: true,
        provider: Some("ngrok".into()),
        public_origin: Some("https://test.ngrok-free.app".into()),
        source: Some("ngrok_api".into()),
    };
    let report = build_doctor_report_with_cloudflared_dir(
        &options(true),
        healthy_gateway(false),
        Some(tunnel),
        None,
        None,
    );
    assert!(report.ok);
    let check = named_check(&report, "tunnel");
    assert_eq!(check.status, Pass);
    assert!(check.detail.contains("ngrok"));
    assert!(check.detail.contains("https://test.ngrok-free.app"));
    assert!(report.next_steps.is_empty());
    let json = serde_json::to_value(report).unwrap();
    assert_eq!(json["tunnel"]["active"], true);
    assert_eq!(json["tunnel"]["provider"], "ngrok");
    assert_eq!(
        json["tunnel"]["public_origin"],
        "https://test.ngrok-free.app"
    );
    assert_eq!(json["tunnel"]["source"], "ngrok_api");
}

#[test]
fn detects_language_without_making_non_english_ui_a_failure() {
    for (lang, expected) in [
        (Some("en-US"), Pass),
        (Some("EN"), Pass),
        (Some("zh-CN"), Warn),
        (Some("english"), Warn),
        (Some(""), Skip),
        (None, Skip),
    ] {
        let report = build_doctor_report_with_cloudflared_dir(
            &options(false),
            healthy_gateway(true),
            None,
            Some(Ok(ready_cdp(lang))),
            None,
        );
        assert!(report.ok);
        let language = named_check(&report, "gemini_language");
        assert_eq!(language.status, expected, "{lang:?}");
        if expected == Warn {
            assert!(
                language
                    .hint
                    .as_deref()
                    .unwrap()
                    .contains("myaccount.google.com/language")
            );
        }
        let input = named_check(&report, "gemini_input");
        assert_eq!(input.status, Pass);
        assert!(input.detail.contains("ui_mode=task"));
        assert!(input.detail.contains("web_model=Hydrogen"));
    }
}

#[test]
fn skips_language_when_cdp_tab_or_dom_probe_is_unavailable() {
    let mut unreachable = ready_cdp(None);
    unreachable.page_tabs = 0;
    unreachable.gemini_tab_found = false;
    unreachable.probe = None;
    unreachable.error = Some("connection refused".into());
    unreachable.hint = Some("generic launch hint".into());
    let report = build_doctor_report_with_cloudflared_dir(
        &options(false),
        healthy_gateway(true),
        None,
        Some(Ok(unreachable)),
        None,
    );
    assert!(!report.ok);
    assert_eq!(named_check(&report, "gemini_language").status, Skip);
    let connection = named_check(&report, "cdp_connection");
    assert_eq!(connection.status, Fail);
    let hint = connection.hint.as_deref().unwrap();
    assert!(hint.starts_with("Start Chrome with remote debugging:"));
    assert!(hint.contains("geminix browser start --cdp-port 9222"));
    assert!(hint.contains("--remote-debugging-port=9222"));
    assert!(hint.contains("--user-data-dir"));
    assert!(hint.contains("google-chrome --remote-debugging-port"));
    assert!(hint.contains("chromium"));

    let fallback_hint = cdp_launch_hint_for(9222, None);
    assert!(fallback_hint.contains("geminix browser start --cdp-port 9222"));
    assert!(fallback_hint.contains("$XDG_CACHE_HOME/geminix/chrome-profile"));
    assert!(fallback_hint.contains("google-chrome --remote-debugging-port=9222"));

    let mut tab_missing = ready_cdp(None);
    tab_missing.gemini_tab_found = false;
    tab_missing.probe = None;
    let mut dom_error = ready_cdp(None);
    dom_error.probe = None;
    dom_error.error = Some("DOM error".into());
    for cdp in [Ok(tab_missing), Ok(dom_error), Err("CDP error".into())] {
        let report = build_doctor_report_with_cloudflared_dir(
            &options(false),
            healthy_gateway(true),
            None,
            Some(cdp),
            None,
        );
        assert!(!report.ok);
        assert_eq!(named_check(&report, "gemini_language").status, Skip);
    }
}

#[test]
fn cdp_failure_surfaces_live_profile_lock_conflict() {
    let mut unreachable = ready_cdp(None);
    unreachable.page_tabs = 0;
    unreachable.gemini_tab_found = false;
    unreachable.probe = None;
    unreachable.error = Some("connection refused".into());
    let profile = Path::new("/tmp/geminix/chrome-profile");
    let lock = ProfileLockStatus::Live {
        pid: 8842,
        hostname: "dev-box".into(),
        cmdline: Some("/usr/bin/google-chrome".into()),
        socket_active: true,
    };
    let report = options(false).build_report_with_context(
        healthy_gateway(true),
        None,
        Some(Ok(unreachable)),
        None,
        Some(profile),
        Some(&lock),
    );
    assert!(!report.ok);
    let connection = named_check(&report, "cdp_connection");
    assert_eq!(connection.status, Fail);
    assert!(connection.detail.contains("8842"), "{}", connection.detail);
    assert!(
        connection.detail.contains("/tmp/geminix/chrome-profile"),
        "{}",
        connection.detail
    );
    let hint = connection.hint.as_deref().unwrap();
    assert!(hint.contains("8842"), "{hint}");
    assert!(hint.contains("SingletonSocket"), "{hint}");
    assert!(
        hint.contains("geminix browser start --cdp-port 9222"),
        "{hint}"
    );
}
